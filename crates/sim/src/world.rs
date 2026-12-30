//! One simulated run: replicas, their disks, the network between them, and
//! the schedule of edits and faults that a seed expands to.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use log_store::{EditError, OpenError, Store};
use merge_core::wire::{self, Msg};
use merge_core::{Envelope, Offered, Op, Replica, ReplicaId, Tag, POISON_WINDOW};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::faults::{Bug, SimDisk};
use crate::network::{Faults, Network, NodeId, Occurrence};
use crate::properties::{check_convergence, check_reclaimed, check_recovery, Committed, Violation};

/// Interval between one replica's acks.
const HEARTBEAT: u64 = 400;
/// Most envelopes sent in reply to one ack; the next ack asks for the rest.
const RESEND_LIMIT: usize = 64;
/// Ack rounds allowed after healing. Three suffice in principle: one to
/// learn what is missing, one to confirm it arrived, one to learn that
/// everyone else has it too.
const HEALING_ROUNDS: usize = 12;

/// What a schedule contains. Counts are for the whole run, spread over random
/// replicas at random times.
#[derive(Debug, Clone)]
pub struct Profile {
    /// How long edits and faults go on, in virtual time units. Healing starts
    /// after this.
    pub duration: u64,
    pub replicas: u64,
    pub edits: u64,
    pub network: Faults,
    pub partitions: u64,
    pub kills: u64,
    pub full_disks: u64,
    /// Flushes that fail.
    pub sync_failures: u64,
    /// Snapshot + compaction attempts.
    pub checkpoints: u64,
    /// Whether a crash may also damage the newest snapshot.
    pub snapshot_rot: bool,
    /// Forged far-future ops from a peer that is not a member.
    pub lamport_bombs: u64,
    pub bug: Option<Bug>,
}

impl Profile {
    /// No faults at all.
    pub fn calm() -> Self {
        Profile {
            duration: 10_000,
            replicas: 3,
            edits: 60,
            network: Faults { latency: (1, 20), drop_permille: 0, dup_permille: 0 },
            partitions: 0,
            kills: 0,
            full_disks: 0,
            sync_failures: 0,
            checkpoints: 0,
            snapshot_rot: false,
            lamport_bombs: 0,
            bug: None,
        }
    }

    /// The mix of faults this seed stands for. Each kind is present in only
    /// some seeds, and at varying rates: with everything always on, common
    /// faults would mask the schedules only rare ones produce.
    pub fn from_seed(seed: u128) -> Self {
        // A separate stream from the scheduler's, which uses the seed as is.
        let mut key = [0x5C; 32];
        key[..16].copy_from_slice(&seed.to_le_bytes());
        let mut rng = ChaCha8Rng::from_seed(key);
        let mut some = |most: u64| if rng.gen_bool(0.6) { rng.gen_range(1..=most) } else { 0 };
        Profile {
            duration: 10_000,
            replicas: 2 + some(3),
            edits: 20 + some(100),
            network: Faults {
                latency: (1, 2 + some(1500)),
                drop_permille: some(400) as u32,
                dup_permille: some(400) as u32,
            },
            partitions: some(5),
            kills: some(6),
            full_disks: some(2),
            sync_failures: some(3),
            checkpoints: some(12),
            snapshot_rot: some(1) == 1,
            lamport_bombs: some(2),
            bug: None,
        }
    }
}

/// The `n`th 16-byte seed of the sequence that starts from `base`.
pub fn seed_at(base: u64, n: u64) -> u128 {
    let mut key = [0; 32];
    key[..8].copy_from_slice(&base.to_le_bytes());
    let mut rng = ChaCha8Rng::from_seed(key);
    rng.set_word_pos(n as u128 * 4);
    rng.gen()
}

/// One line of a run's trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TraceEvent {
    Edited { replica: u64, seq: u64 },
    EditRefused { replica: u64 },
    Received { replica: u64, origin: u64, seq: u64, offered: u64 },
    Acked { replica: u64, by: u64 },
    Checkpointed { replica: u64, floor: u64 },
    Partitioned { a: u64, b: u64, window: u64 },
    DiskFull { replica: u64 },
    DiskFreed { replica: u64 },
    SyncWillFail { replica: u64 },
    Bombed { replica: u64 },
    Crashed { replica: u64, power_lost: bool, snapshot_damaged: bool },
    Recovered { replica: u64, digest: u32, in_flight_survived: bool },
    Healed,
}

/// How much of everything a run contained, so that a passing soak can show it
/// was not passing vacuously.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub edits: u64,
    pub refused_edits: u64,
    pub reopened_after_sync_failure: u64,
    pub duplicates: u64,
    pub out_of_order: u64,
    pub messages: u64,
    pub dropped: u64,
    pub partitions: u64,
    pub crashes: u64,
    pub crashes_mid_write: u64,
    pub damaged_snapshots: u64,
    pub tombstones_dropped: u64,
    pub quarantined: u64,
    /// Edits with the same logical time as another author's.
    pub equal_times: u64,
    /// Inserts next to an element that someone else had already deleted.
    pub built_on_deleted: u64,
    /// Most tombstones any replica held at once.
    pub peak_tombstones: u64,
}

impl Stats {
    pub fn add(&mut self, other: &Stats) {
        self.edits += other.edits;
        self.refused_edits += other.refused_edits;
        self.reopened_after_sync_failure += other.reopened_after_sync_failure;
        self.duplicates += other.duplicates;
        self.out_of_order += other.out_of_order;
        self.messages += other.messages;
        self.dropped += other.dropped;
        self.partitions += other.partitions;
        self.crashes += other.crashes;
        self.crashes_mid_write += other.crashes_mid_write;
        self.damaged_snapshots += other.damaged_snapshots;
        self.tombstones_dropped += other.tombstones_dropped;
        self.quarantined += other.quarantined;
        self.equal_times += other.equal_times;
        self.built_on_deleted += other.built_on_deleted;
        self.peak_tombstones = self.peak_tombstones.max(other.peak_tombstones);
    }
}

/// Everything there is to know about a finished run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub seed: u128,
    pub violation: Option<Violation>,
    /// `(virtual time, event)`, in order.
    pub trace: Vec<(u64, TraceEvent)>,
    /// Final serialized state per replica (empty for one that is down).
    pub states: Vec<Vec<u8>>,
    pub stats: Stats,
}

impl Outcome {
    /// FNV-1a over the trace and the final states.
    pub fn fingerprint(&self) -> u64 {
        let mut h = Fnv(0xcbf2_9ce4_8422_2325);
        self.trace.hash(&mut h);
        self.states.hash(&mut h);
        h.0
    }
}

struct Fnv(u64);

impl Hasher for Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ *b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Plays out `seed` under `profile`.
pub fn run(seed: u128, profile: &Profile) -> Outcome {
    let mut world = World::new(seed, profile);
    let violation = world.play().err();
    let (_, dropped) = world.net.counts();
    world.stats.dropped = dropped;
    let states = world.nodes.iter().map(|n| match &n.process {
        Process::Up(store) => store.replica().doc().snapshot_bytes(),
        Process::Down { .. } => Vec::new(),
    });
    Outcome { seed, violation, states: states.collect(), trace: world.trace, stats: world.stats }
}

#[derive(Debug, Clone, Copy)]
enum Action {
    Edit,
    Heartbeat,
    Checkpoint,
    Kill,
    Restart,
    FillDisk,
    FreeDisk,
    FailSync,
    Bomb,
    Partition,
    Heal,
}

enum Process {
    Up(Box<Store<SimDisk>>),
    /// Holds what it had committed when it died.
    Down { committed: Box<Replica> },
}

struct Node {
    id: ReplicaId,
    disk: SimDisk,
    process: Process,
    /// The newest snapshot on disk is damaged. A second one must not be
    /// before the store has written another: two generations are kept, so
    /// one bad one is survivable and two are not.
    snapshot_damaged: bool,
}

struct World<'a> {
    profile: &'a Profile,
    net: Network<Vec<u8>>,
    nodes: Vec<Node>,
    actions: Vec<(usize, Action)>,
    committed: Committed,
    trace: Vec<(u64, TraceEvent)>,
    stats: Stats,
}

type Checked<T = ()> = Result<T, Violation>;

impl<'a> World<'a> {
    fn new(seed: u128, profile: &'a Profile) -> Self {
        let members = 1..=profile.replicas;
        let nodes = members.map(|n| {
            let (id, disk) = (ReplicaId(n), SimDisk::new());
            if profile.bug == Some(Bug::LyingDisk) {
                disk.lie_about_sync();
            }
            let store = open(&disk, id, profile).expect("an empty disk opens");
            Node { id, disk, process: Process::Up(Box::new(store)), snapshot_damaged: false }
        });
        World {
            profile,
            net: Network::new(seed, profile.network.clone()),
            nodes: nodes.collect(),
            actions: Vec::new(),
            committed: Committed::new(),
            trace: Vec::new(),
            stats: Stats::default(),
        }
    }

    fn play(&mut self) -> Checked {
        let p = self.profile;
        let planned = [
            (Action::Edit, p.edits),
            (Action::Partition, p.partitions),
            (Action::Kill, p.kills),
            (Action::FillDisk, p.full_disks),
            (Action::FailSync, p.sync_failures),
            (Action::Checkpoint, p.checkpoints),
            (Action::Bomb, p.lamport_bombs),
        ];
        for (action, count) in planned {
            for _ in 0..count {
                let (node, at) = (self.any_node(), self.net.gen_range(0, self.profile.duration));
                self.after(at, node, action);
            }
        }
        for node in 0..self.nodes.len() {
            let at = self.net.gen_range(0, HEARTBEAT);
            self.after(at, node, Action::Heartbeat);
        }
        self.after(self.profile.duration, 0, Action::Heal);

        self.drain()?;
        self.converge()
    }

    fn drain(&mut self) -> Checked {
        while let Some(occurrence) = self.net.next_occurrence() {
            match occurrence {
                Occurrence::Delivered(d) => self.deliver(d.to, d.payload)?,
                Occurrence::Timer(token) => {
                    let (node, action) = self.actions[token as usize];
                    self.act(node, action)?;
                }
            }
        }
        Ok(())
    }

    /// The network is healed and every replica is up. Gossip until everyone
    /// has everything, then check.
    fn converge(&mut self) -> Checked {
        for _ in 0..HEALING_ROUNDS {
            for node in 0..self.nodes.len() {
                self.send_ack(node);
            }
            self.drain()?;
        }
        check_convergence(&self.committed, &self.replicas())?;

        // One last compaction with nothing outstanding, and one last restart.
        for node in 0..self.nodes.len() {
            self.checkpoint(node)?;
        }
        check_convergence(&self.committed, &self.replicas())?;
        check_reclaimed(&self.replicas())?;
        for node in 0..self.nodes.len() {
            self.crash(node, true);
            self.restart(node)?;
        }
        check_convergence(&self.committed, &self.replicas())?;
        self.count_conflicts();
        Ok(())
    }

    fn count_conflicts(&mut self) {
        let mut at_time: BTreeMap<_, u64> = BTreeMap::new();
        let mut deletes: BTreeMap<Tag, Vec<_>> = BTreeMap::new();
        for env in self.committed.values() {
            *at_time.entry(env.lamport()).or_default() += 1;
            if let Op::Del { target, ts } = &env.op {
                deletes.entry(*target).or_default().push((env.origin, *ts));
            }
        }
        self.stats.equal_times = at_time.values().map(|n| n - 1).sum();
        // Nobody inserts next to what they know to be deleted. So if the
        // delete is not even newer, the two were concurrent.
        let built_on_deleted = |env: &&Envelope| match &env.op {
            Op::Ins { after: Some(parent), .. } => deletes.get(parent).is_some_and(|deletes| {
                deletes.iter().any(|(by, ts)| *by != env.origin && *ts <= env.lamport())
            }),
            _ => false,
        };
        self.stats.built_on_deleted =
            self.committed.values().filter(built_on_deleted).count() as u64;
    }

    fn act(&mut self, node: usize, action: Action) -> Checked {
        match action {
            Action::Edit => return self.edit(node),
            Action::Checkpoint => return self.checkpoint(node),
            Action::Restart => return self.restart(node),
            Action::Heal => return self.heal(),
            Action::Heartbeat => {
                self.send_ack(node);
                if self.net.now() + HEARTBEAT < self.profile.duration {
                    self.after(HEARTBEAT, node, Action::Heartbeat);
                }
            }
            Action::Kill => {
                // Either between operations, or a few disk operations into
                // whatever this replica does next.
                match self.net.gen_range(0, 4) {
                    0 => self.crash_if_up(node),
                    _ => {
                        let operations = self.net.gen_range(0, 12);
                        self.nodes[node].disk.kill_after(operations);
                    }
                }
            }
            Action::FillDisk => {
                let bytes = self.net.gen_range(0, 400) as usize;
                self.nodes[node].disk.fill_after(bytes);
                self.note(TraceEvent::DiskFull { replica: self.nodes[node].id.0 });
                let delay = self.net.gen_range(1, self.profile.duration / 4);
                self.after(delay, node, Action::FreeDisk);
            }
            Action::FreeDisk => {
                self.nodes[node].disk.free_space();
                self.note(TraceEvent::DiskFreed { replica: self.nodes[node].id.0 });
            }
            Action::FailSync => {
                let after = self.net.gen_range(0, 8);
                self.nodes[node].disk.fail_sync_after(after);
                self.note(TraceEvent::SyncWillFail { replica: self.nodes[node].id.0 });
            }
            Action::Bomb => {
                let to = self.nodes[node].id;
                let origin = ReplicaId(u64::MAX);
                let counter = self.net.gen_range(POISON_WINDOW * 2, u64::MAX);
                let op = Op::Ins { tag: Tag { replica: origin, counter }, after: None, val: '☠' };
                self.net.send(origin.0, to.0, frame(vec![Envelope { origin, seq: 1, op }]));
                self.note(TraceEvent::Bombed { replica: to.0 });
            }
            Action::Partition => {
                let other = (node + 1 + self.net.gen_range(0, self.profile.replicas - 1) as usize)
                    % self.nodes.len();
                let (a, b) = (self.nodes[node].id.0, self.nodes[other].id.0);
                let window = self.net.gen_range(1, self.profile.duration / 2);
                self.net.partition(a, b, window);
                self.stats.partitions += 1;
                self.note(TraceEvent::Partitioned { a, b, window });
            }
        }
        Ok(())
    }

    fn heal(&mut self) -> Checked {
        self.note(TraceEvent::Healed);
        self.net.heal();
        self.net.set_faults(Faults { drop_permille: 0, ..self.profile.network.clone() });
        for node in 0..self.nodes.len() {
            let disk = &self.nodes[node].disk;
            disk.free_space();
            disk.sync_works_again();
            disk.restart_process(); // disarms a fuse that never blew
            if let Process::Down { .. } = self.nodes[node].process {
                self.restart(node)?;
            }
        }
        Ok(())
    }

    // --- What replicas do -------------------------------------------------

    fn edit(&mut self, node: usize) -> Checked {
        let Process::Up(store) = &mut self.nodes[node].process else {
            return Ok(());
        };
        let visible = store.replica().doc().visible();
        let seen_before = store.replica().seen().clone();
        let kind = self.net.gen_range(0, 100);
        // Often near the end, as typing is; otherwise anywhere.
        let n = visible.len() as u64;
        let pick = if n > 0 && self.net.gen_range(0, 3) == 0 { n - 1 } else { self.net.gen_range(0, n + 1) };
        let target = visible.get(pick as usize).map(|(tag, _)| *tag);
        let letter = (b'a' + self.net.gen_range(0, 26) as u8) as char;
        let result = match target {
            Some(tag) if kind < 30 => store.delete(tag),
            Some(tag) if kind < 45 => {
                store.set(tag, ["bold", "color"][kind as usize % 2].into(), letter.into())
            }
            after => store.insert(after, letter),
        };
        let replica = store.replica().id().0;
        match result {
            Ok(env) => {
                self.stats.edits += 1;
                self.note(TraceEvent::Edited { replica, seq: env.seq });
                self.record(env.clone())?;
                self.broadcast(node, frame(vec![env]));
            }
            Err(EditError::Mint(e)) => unreachable!("the target was visible: {e:?}"),
            Err(EditError::Io(_)) => {
                if *store.replica().seen() != seen_before {
                    return Err(Violation::RefusedEditChangedState { replica });
                }
                if !self.crash_if_dead(node) {
                    self.stats.refused_edits += 1;
                    self.note(TraceEvent::EditRefused { replica });
                }
            }
        }
        Ok(())
    }

    fn deliver(&mut self, to: NodeId, payload: Vec<u8>) -> Checked {
        self.stats.messages += 1;
        let node = to as usize - 1;
        if let Process::Down { .. } = self.nodes[node].process {
            return Ok(());
        }
        match wire::decode(&payload).expect("the network does not damage frames") {
            Msg::Ops(envelopes) => {
                for env in envelopes {
                    if !self.receive(node, env)? {
                        break;
                    }
                }
            }
            Msg::Ack(ack) => {
                let Process::Up(store) = &mut self.nodes[node].process else { return Ok(()) };
                let missing: Vec<Envelope> =
                    store.replica().missing_from(&ack).take(RESEND_LIMIT).cloned().collect();
                let from = ack.from.0;
                store.receive_ack(ack);
                self.note(TraceEvent::Acked { replica: to, by: from });
                if !missing.is_empty() && self.profile.bug != Some(Bug::NoResend) {
                    self.net.send(to, from, frame(missing));
                }
            }
        }
        Ok(())
    }

    /// Returns whether the replica is still up.
    fn receive(&mut self, node: usize, env: Envelope) -> Checked<bool> {
        let Process::Up(store) = &mut self.nodes[node].process else { return Ok(false) };
        let (replica, origin, seq) = (store.replica().id().0, env.origin.0, env.seq);
        let honest = origin <= self.profile.replicas;
        // An I/O error means "not now": the envelope stays held, or if the
        // replica died, peers will resend it.
        let Ok(offered) = store.receive(env) else {
            return Ok(!self.crash_if_dead(node));
        };
        let held = store.replica().held_len() > 0;
        match offered {
            Offered::Accepted if held => self.stats.out_of_order += 1,
            Offered::Accepted => {}
            Offered::Duplicate => self.stats.duplicates += 1,
            Offered::Quarantined if honest => {
                return Err(Violation::Rejected { replica, origin, seq });
            }
            Offered::Quarantined => self.stats.quarantined += 1,
        }
        self.stats.peak_tombstones =
            self.stats.peak_tombstones.max(store.replica().doc().tombstones() as u64);
        self.note(TraceEvent::Received { replica, origin, seq, offered: offered as u64 });
        Ok(true)
    }

    fn send_ack(&mut self, node: usize) {
        let Process::Up(store) = &mut self.nodes[node].process else { return };
        // Pick up anything a full disk had kept waiting.
        if store.commit_ready().is_err() && self.crash_if_dead(node) {
            return;
        }
        let Process::Up(store) = &self.nodes[node].process else { return };
        let bytes = wire::encode(&Msg::Ack(store.replica().ack()));
        self.broadcast(node, bytes);
    }

    fn checkpoint(&mut self, node: usize) -> Checked {
        let Process::Up(store) = &mut self.nodes[node].process else { return Ok(()) };
        if self.profile.bug == Some(Bug::EagerGc) {
            let mut ack = store.replica().ack();
            ack.complete = ack.frontier;
            ack.seen.clear();
            for peer in 1..=self.profile.replicas {
                store.receive_ack(merge_core::Ack { from: ReplicaId(peer), ..ack.clone() });
            }
        }
        let before = store.replica().doc().tombstones();
        let result = store.checkpoint();
        let doc = store.replica().doc();
        self.stats.tombstones_dropped += (before - doc.tombstones()) as u64;
        let (replica, floor) = (store.replica().id().0, doc.floor().0);
        if result.is_ok() {
            self.nodes[node].snapshot_damaged = false;
            self.note(TraceEvent::Checkpointed { replica, floor });
        } else {
            self.crash_if_dead(node);
        }
        Ok(())
    }

    // --- Crashing and coming back -----------------------------------------

    /// After a failed operation: whether that was the end of the process.
    fn crash_if_dead(&mut self, node: usize) -> bool {
        let n = &self.nodes[node];
        let dead = n.disk.is_dead();
        // After a failed flush the store asks to be reopened. A process that
        // cannot trust its own log might as well restart.
        let must_reopen = matches!(&n.process, Process::Up(store) if store.must_reopen());
        self.stats.crashes_mid_write += dead as u64;
        self.stats.reopened_after_sync_failure += (must_reopen && !dead) as u64;
        if dead || must_reopen {
            self.crash_if_up(node);
        }
        dead || must_reopen
    }

    fn crash_if_up(&mut self, node: usize) {
        if let Process::Up(_) = self.nodes[node].process {
            let power_lost = self.net.gen_range(0, 2) == 0;
            self.crash(node, power_lost);
            let delay = self.net.gen_range(1, self.profile.duration / 5);
            self.after(delay, node, Action::Restart);
        }
    }

    fn crash(&mut self, node: usize, power_lost: bool) {
        let n = &mut self.nodes[node];
        if let Process::Up(store) = &n.process {
            let committed = Box::new(store.replica().clone());
            n.process = Process::Down { committed };
        }
        let net = &mut self.net;
        if power_lost {
            n.disk.lose_power(|choices| net.gen_range(0, choices));
        } else {
            n.disk.restart_process();
        }
        let mut snapshot_damaged = false;
        if self.profile.snapshot_rot && !n.snapshot_damaged && net.gen_range(0, 2) == 0 {
            snapshot_damaged = n.disk.damage_newest_snapshot();
            n.snapshot_damaged = snapshot_damaged;
        }
        let replica = n.id.0;
        self.stats.crashes += 1;
        self.stats.damaged_snapshots += snapshot_damaged as u64;
        self.note(TraceEvent::Crashed { replica, power_lost, snapshot_damaged });
    }

    fn restart(&mut self, node: usize) -> Checked {
        let Process::Down { committed } = &self.nodes[node].process else {
            return Ok(());
        };
        let (id, disk) = (self.nodes[node].id, &self.nodes[node].disk);
        // Recovery itself may be interrupted, except while healing.
        if self.net.now() < self.profile.duration && self.net.gen_range(0, 4) == 0 {
            let operations = self.net.gen_range(0, 4);
            disk.kill_after(operations);
        }
        let store = match open(disk, id, self.profile) {
            Ok(store) => store,
            Err(OpenError::Io(_)) if self.net.now() < self.profile.duration => {
                // Died again, or a flush failed. Either way, try again later.
                self.crash(node, true);
                let delay = self.net.gen_range(1, self.profile.duration / 5);
                self.after(delay, node, Action::Restart);
                return Ok(());
            }
            Err(e) => {
                return Err(Violation::Unrecoverable { replica: id.0, error: e.to_string() });
            }
        };
        let in_flight = check_recovery(committed, store.replica())?;
        let digest = store.replica().doc().digest();
        self.nodes[node].process = Process::Up(Box::new(store));
        self.note(TraceEvent::Recovered {
            replica: id.0,
            digest,
            in_flight_survived: in_flight.is_some(),
        });
        // It was never announced, but it is committed now, and the next ack
        // will tell peers about it.
        in_flight.map_or(Ok(()), |env| self.record(env))
    }

    // --- Plumbing ---------------------------------------------------------

    /// Notes that an op exists. The same one may be recorded more than once.
    fn record(&mut self, env: Envelope) -> Checked {
        let known = self.committed.entry((env.origin, env.seq)).or_insert_with(|| env.clone());
        if *known != env {
            return Err(Violation::Equivocation { replica: env.origin.0, seq: env.seq });
        }
        Ok(())
    }

    fn broadcast(&mut self, from: usize, payload: Vec<u8>) {
        for to in (0..self.nodes.len()).filter(|to| *to != from) {
            self.net.send(self.nodes[from].id.0, self.nodes[to].id.0, payload.clone());
        }
    }

    fn after(&mut self, delay: u64, node: usize, action: Action) {
        self.net.set_timer(delay, self.actions.len() as u64);
        self.actions.push((node, action));
    }

    fn any_node(&mut self) -> usize {
        self.net.gen_range(0, self.nodes.len() as u64) as usize
    }

    fn note(&mut self, event: TraceEvent) {
        self.trace.push((self.net.now(), event));
    }

    fn replicas(&self) -> Vec<&Replica> {
        self.nodes
            .iter()
            .map(|n| match &n.process {
                Process::Up(store) => store.replica(),
                Process::Down { committed } => committed,
            })
            .collect()
    }
}

fn open(disk: &SimDisk, id: ReplicaId, p: &Profile) -> Result<Store<SimDisk>, OpenError> {
    // Small segments, so that rotation and pruning happen constantly.
    let members = (1..=p.replicas).map(ReplicaId);
    Ok(Store::open(disk.clone(), id, members)?.with_segment_cap(500))
}

fn frame(envelopes: Vec<Envelope>) -> Vec<u8> {
    wire::encode(&Msg::Ops(envelopes))
}
