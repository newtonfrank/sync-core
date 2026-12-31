// The page: a text field bound to a session, and the chart above which its
// state is spelled out.

import { moveCursor, spliceBetween } from "./edit";
import { Recorder } from "./instrument";
import { Session } from "./sync";

declare global {
  interface Window {
    /** For the browser tests. */
    session?: Session;
  }
}

const element = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const field = element<HTMLTextAreaElement>("text");
const status = element("status");
const problem = element("problem");
const link = element<HTMLButtonElement>("link");

const doc = new URLSearchParams(location.search).get("doc") || "welcome";
const relay = import.meta.env["VITE_RELAY"] ?? `ws://${location.hostname}:8787`;

element("name").textContent = `Shared document “${doc}”`;
element<HTMLAnchorElement>("another").href = location.href;
document.title = `${doc} | sync-core`;

try {
  start(await Session.open(doc, relay));
} catch (error) {
  console.error(error);
  status.textContent = "Not open";
  warn("This browser would not let the page store anything, so the document cannot be opened. Leave private browsing, or free up some space, and reload.");
}

function warn(text: string) {
  problem.textContent = text;
  problem.hidden = false;
}

function start(session: Session) {
  window.session = session;
  const recorder = new Recorder(element("chart"), element("pens"), session.id);

  // --- The text ---

  // A text field cannot hold a carriage return; a peer's might.
  const current = () => session.show().replaceAll("\r", "\u240D");
  /** What the field held after the last change the session knows of. */
  let before = current();
  let composing = false;

  function show() {
    // While an input method is composing, the field must not be touched.
    // The session goes on counting positions in the text it showed last, so
    // the edit will mean what the user saw.
    if (composing) return;
    const text = current();
    if (text === field.value) return;
    const { selectionStart, selectionEnd, selectionDirection, scrollTop } = field;
    const start = moveCursor(field.value, text, selectionStart);
    const end = moveCursor(field.value, text, selectionEnd);
    field.value = before = text;
    field.setSelectionRange(start, end, selectionDirection);
    field.scrollTop = scrollTop;
  }

  function edit() {
    if (composing) return report(); // not saved until it is done
    const { index, remove, insert } = spliceBetween(before, field.value, field.selectionStart);
    before = field.value;
    session.splice(index, remove, insert);
    show();
  }

  field.value = before;
  field.disabled = false;
  field.addEventListener("input", edit);
  field.addEventListener("compositionstart", () => (composing = true));
  field.addEventListener("compositionend", () => {
    composing = false;
    edit();
  });

  // --- The rest ---

  addEventListener("beforeunload", (event) => {
    if ((session.saving || field.value !== before) && session.failure === undefined) event.preventDefault();
  });

  link.disabled = false;
  link.addEventListener("click", () => {
    if (session.link === "disconnected") session.connect();
    else session.disconnect();
  });

  // Says "saving" at once, but "saved" only after a pause, so that it does
  // not flicker with every key.
  let unsaved = false;
  let calm: ReturnType<typeof setTimeout> | undefined;
  function saveNote(): string {
    if (session.failure !== undefined) return "not saved";
    if (session.saving || field.value !== before) {
      unsaved = true;
      clearTimeout(calm);
      calm = undefined;
    } else if (unsaved) {
      calm ??= setTimeout(() => {
        unsaved = false;
        calm = undefined;
        report();
      }, 300);
    }
    return unsaved ? "saving" : `saved in ${session.storage === "opfs" ? "a private file" : "IndexedDB"}`;
  }

  let announce: ReturnType<typeof setTimeout> | undefined;
  function report() {
    // Only if it differs: WebKit drops a click whose text was replaced between
    // press and release.
    const label = session.link === "disconnected" ? "Reconnect" : "Disconnect";
    if (link.textContent !== label) link.textContent = label;
    link.disabled = session.failure !== undefined;
    field.readOnly = session.failure !== undefined;
    if (session.failure !== undefined) {
      warn("This tab can no longer save, so editing is off. Copy anything you still need, free up some space, and reload.");
    }

    if (session.damaged > 0 && problem.hidden) {
      warn("A saved copy of this document is damaged and was left alone. Edits that only it had are missing here. Everything else arrives from other tabs and devices as they connect.");
    }

    recorder.report(session.id, true, saveNote());
    for (const id of new Set([...recorder.known(), ...session.peers.keys()])) {
      if (id === session.id) continue;
      const peer = session.link === "connected" ? session.peers.get(id) : undefined;
      recorder.report(id, peer !== undefined, !peer ? "not heard from" : peer.same ? "identical ✓" : "catching up");
    }

    // Most changes last a moment. Only say what is still true a little later.
    clearTimeout(announce);
    announce = setTimeout(() => {
      const text = summary(session);
      if (status.textContent !== text) status.textContent = text;
    }, 200);
  }

  session.on = {
    text: show,
    ops: (author, count) => recorder.edited(author, count),
    status: report,
  };
  report();
}

function summary({ failure, link, peers }: Session): string {
  if (failure !== undefined) return "Stopped";
  if (link === "disconnected") return "Disconnected. Edits stay in this tab until you reconnect.";
  if (link === "connecting") return "The relay is not answering. Edits are saved here; trying again.";
  if (peers.size === 0) return "Connected. Nobody else has this document open.";
  const same = [...peers.values()].filter((peer) => peer.same).length;
  const others = ["the other replica", "both other replicas"][peers.size - 1] ?? `all ${peers.size} other replicas`;
  if (same === peers.size) return `✓ Identical to ${others}`;
  return `Catching up with ${peers.size - same} of ${peers.size} other ${peers.size === 1 ? "replica" : "replicas"}`;
}
