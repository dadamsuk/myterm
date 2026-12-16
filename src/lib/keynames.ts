/**
 * Key names for the control API's send_keys ("Enter", "Ctrl+C", "Shift+Tab",
 * "Up", "F5", "y") turned into the bytes a terminal sends for them.
 */

const TILDE: Record<string, number> = {
  insert: 2,
  delete: 3,
  del: 3,
  pageup: 5,
  pgup: 5,
  pagedown: 6,
  pgdn: 6,
  f5: 15,
  f6: 17,
  f7: 18,
  f8: 19,
  f9: 20,
  f10: 21,
  f11: 23,
  f12: 24,
};

/** Keys sent as CSI/SS3 + a final letter. */
const LETTER: Record<string, string> = { up: "A", down: "B", right: "C", left: "D", home: "H", end: "F" };
const FKEY: Record<string, string> = { f1: "P", f2: "Q", f3: "R", f4: "S" };

const PLAIN: Record<string, string> = {
  enter: "\r",
  return: "\r",
  tab: "\t",
  escape: "\x1b",
  esc: "\x1b",
  backspace: "\x7f",
  space: " ",
};

/** Names the API accepts, for the command list. */
export const KEY_NAMES =
  "Enter, Tab, Escape, Backspace, Space, Up, Down, Left, Right, Home, End, PageUp, PageDown, Insert, Delete, F1–F12, " +
  "or a single character; with Ctrl+, Alt+ or Shift+ in front (Ctrl+C, Shift+Tab, Alt+Enter, Ctrl+Left)";

/** The bytes for one key. `appCursor`: the program asked for application
 *  cursor keys, so plain arrows are ESC O x. Throws on a name it does not know. */
export function keyBytes(spec: string, appCursor = false): string {
  const raw = spec.trim();
  // "Ctrl++" names the + key.
  const parts = raw.endsWith("++") ? [...raw.slice(0, -2).split("+"), "+"] : raw.split("+");
  const keyName = parts.pop() ?? "";
  let ctrl = false;
  let alt = false;
  let shift = false;
  for (const m of parts) {
    const l = m.trim().toLowerCase();
    if (l === "ctrl" || l === "control") ctrl = true;
    else if (l === "alt" || l === "meta" || l === "option") alt = true;
    else if (l === "shift") shift = true;
    else throw new Error(`Unknown modifier "${m}" in "${spec}"`);
  }
  if (!keyName) throw new Error(`No key in "${spec}"`);
  const k = keyName.toLowerCase();
  // xterm's modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
  const mod = 1 + (shift ? 1 : 0) + (alt ? 2 : 0) + (ctrl ? 4 : 0);

  if (k in LETTER) {
    const f = LETTER[k];
    if (mod > 1) return `\x1b[1;${mod}${f}`;
    return appCursor ? `\x1bO${f}` : `\x1b[${f}`;
  }
  if (k in FKEY) return mod > 1 ? `\x1b[1;${mod}${FKEY[k]}` : `\x1bO${FKEY[k]}`;
  if (k in TILDE) return mod > 1 ? `\x1b[${TILDE[k]};${mod}~` : `\x1b[${TILDE[k]}~`;

  let out: string;
  if (k in PLAIN) {
    out = PLAIN[k];
    if (k === "tab" && shift) out = "\x1b[Z";
    // As myterm's own Shift+Enter: a newline in Claude Code's prompt.
    else if ((k === "enter" || k === "return") && shift) out = "\x1b\r";
    else if (k === "space" && ctrl) out = "\x00";
    else if (k === "backspace" && ctrl) out = "\b";
  } else if ([...keyName].length === 1) {
    out = shift ? keyName.toUpperCase() : keyName;
    if (ctrl) {
      const c = out.toUpperCase().charCodeAt(0);
      if (c >= 64 && c <= 95) out = String.fromCharCode(c - 64); // Ctrl+A..Z, [ \ ] ^ _
      else if (out === "?") out = "\x7f";
      else if (out === "/") out = "\x1f";
      else if (out === " ") out = "\x00";
      else throw new Error(`Ctrl+${keyName} has no terminal code`);
    }
  } else {
    throw new Error(`Unknown key "${keyName}". Known: ${KEY_NAMES}`);
  }
  return alt ? "\x1b" + out : out;
}
