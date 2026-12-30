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
  const shown = () => session.text.replaceAll("\r", "\u240D");
  let before = shown();
  let composing = false;

  function show() {
    const text = shown();
    if (composing || text === field.value) return;
    const { selectionStart, selectionEnd, selectionDirection, scrollTop } = field;
    const start = moveCursor(field.value, text, selectionStart);
    const end = moveCursor(field.value, text, selectionEnd);
    field.value = before = text;
    field.setSelectionRange(start, end, selectionDirection);
    field.scrollTop = scrollTop;
  }

  function edit() {
    // While an input method is composing, the field must not be touched, so
    // it may lag behind the document. What the user did is the difference
    // from what the field last showed; where that now belongs is found by
    // moving its position along with the changes since.
    if (composing) return;
    const { index, remove, insert } = spliceBetween(before, field.value);
    const current = shown();
    const units = [...before].slice(0, index).join("").length;
    const moved = [...current.slice(0, moveCursor(before, current, units))].length;
    before = field.value;
    session.splice(moved, remove, insert);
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
    if (session.saving && session.failure === undefined) event.preventDefault();
  });

  link.disabled = false;
  link.addEventListener("click", () => {
    if (session.link === "disconnected") session.connect();
    else session.disconnect();
  });

  let announce: ReturnType<typeof setTimeout> | undefined;
  function report() {
    link.textContent = session.link === "disconnected" ? "Reconnect" : "Disconnect";
    link.disabled = session.failure !== undefined;
    field.readOnly = session.failure !== undefined;
    if (session.failure !== undefined) {
      warn("This tab can no longer save, so editing is off. Copy anything you still need, free up some space, and reload.");
    }

    recorder.report(session.id, true, `saved in ${session.storage === "opfs" ? "a private file" : "IndexedDB"}`);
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
  if (session.damaged > 0) {
    warn("A saved copy of this document is damaged and was left alone. This tab started a new one, and will fill it from any other tab or device that is connected.");
  }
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
