// The strip chart: one pen per replica, drawing its edits as they become
// known to this tab. A pen is on the paper while this tab can hear that
// replica and lifted while it cannot, so a partition is a gap in the line,
// and healing it is a spike right after the gap.

const WINDOW = 60_000;
const HEAVY_RULE_EVERY = 10_000;
/** Edits closer together than this are drawn as one stroke. */
const STROKE = 330;

interface Pen {
  item: HTMLLIElement;
  note: HTMLSpanElement;
  edits: { at: number; count: number }[];
  /** Stretches of time on the paper; the last may still be open. */
  down: { from: number; to: number }[];
}

export class Recorder {
  private pens = new Map<bigint, Pen>();
  private context: CanvasRenderingContext2D;
  private calm = matchMedia("(prefers-reduced-motion: reduce)");
  private drawnAt = 0;

  constructor(
    private canvas: HTMLCanvasElement,
    private list: HTMLElement,
    private self: bigint,
  ) {
    this.context = canvas.getContext("2d")!;
    this.pen(self);
    const frame = (time: number) => {
      // A chart that jumps once a second is still readable, and does not
      // move all the time.
      if (time - this.drawnAt >= (this.calm.matches ? 1_000 : 40)) {
        this.drawnAt = time;
        this.draw();
      }
      requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
  }

  edited(replica: bigint, count: number) {
    const { edits } = this.pen(replica);
    const last = edits.at(-1);
    if (last && Date.now() - last.at < STROKE) last.count += count;
    else edits.push({ at: Date.now(), count });
  }

  /** Sets whether `replica` can be heard, and what to say about it. */
  report(replica: bigint, heard: boolean, note: string) {
    const pen = this.pen(replica);
    const now = Date.now();
    const last = pen.down.at(-1);
    const drawing = last?.to === Infinity;
    if (heard && !drawing) pen.down.push({ from: now, to: Infinity });
    if (!heard && drawing) last.to = now;
    pen.down = pen.down.filter((stretch) => stretch.to > now - WINDOW);
    pen.edits = pen.edits.filter((edit) => edit.at > now - WINDOW);
    const total = pen.edits.reduce((sum, edit) => sum + edit.count, 0);
    const text = `${total.toLocaleString("en")} ${total === 1 ? "edit" : "edits"}, ${note}`;
    if (pen.note.textContent !== text) pen.note.textContent = text;
  }

  known(): Iterable<bigint> {
    return this.pens.keys();
  }

  private pen(replica: bigint): Pen {
    let pen = this.pens.get(replica);
    if (!pen) {
      const item = document.createElement("li");
      item.style.setProperty("--ink", `var(--pen-${(this.pens.size % 4) + 1})`);
      const name = document.createElement("strong");
      name.textContent = replica === this.self ? "This tab" : shortName(replica);
      const note = document.createElement("span");
      item.append(name, note);
      this.list.append(item);
      pen = { item, note, edits: [], down: [] };
      this.pens.set(replica, pen);
    }
    return pen;
  }

  private draw() {
    const { canvas, context: c } = this;
    const { width, height } = canvas.getBoundingClientRect();
    const scale = devicePixelRatio;
    if (canvas.width !== Math.round(width * scale) || canvas.height !== Math.round(height * scale)) {
      canvas.width = Math.round(width * scale);
      canvas.height = Math.round(height * scale);
    }
    c.setTransform(scale, 0, 0, scale, 0, 0);
    c.clearRect(0, 0, width, height);

    const now = Date.now();
    const x = (at: number) => width - 12 - ((now - at) / WINDOW) * (width - 12);

    // The ruling moves with the paper.
    c.strokeStyle = getComputedStyle(canvas).getPropertyValue("--rule");
    for (let at = now - (now % 2_000); at > now - WINDOW; at -= 2_000) {
      c.lineWidth = at % HEAVY_RULE_EVERY === 0 ? 2 : 1;
      c.beginPath();
      c.moveTo(x(at), 0);
      c.lineTo(x(at), height);
      c.stroke();
    }

    for (const pen of this.pens.values()) {
      const base = pen.item.offsetTop + pen.item.offsetHeight - 14;
      c.strokeStyle = getComputedStyle(pen.item).color;
      c.lineWidth = 2;
      c.lineJoin = "round";
      for (const { from, to } of pen.down) {
        c.beginPath();
        c.moveTo(x(Math.max(from, now - WINDOW)), base);
        c.lineTo(x(Math.min(to, now)), base);
        c.stroke();
      }
      for (const { at, count } of pen.edits) {
        const kick = Math.min(40, 8 + 7 * Math.log2(count));
        c.beginPath();
        c.moveTo(x(at) - 3, base);
        c.lineTo(x(at) - 1, base - kick);
        c.lineTo(x(at) + 1, base + kick / 5);
        c.lineTo(x(at) + 3, base);
        c.stroke();
      }
    }
  }
}

function shortName(replica: bigint): string {
  return `Replica ${replica.toString(16).padStart(16, "0").slice(0, 4)}`;
}
