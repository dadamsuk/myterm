/**
 * The control API's commands (spec section 16). The backend (control.rs)
 * takes HTTP requests on 127.0.0.1, checks the token, and hands each one here
 * as an "api-request" event; the answer goes back through `api_reply`.
 *
 * Commands do what the matching clicks and keys do, through the same
 * actions, so the app behaves the same however it is driven. `commands`
 * lists them all with their arguments, for programs to discover.
 */
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { api, type HostInfo, type ListMode } from "./api";
import {
  activeRow,
  app,
  basename,
  fontSize,
  hostInfo,
  isReachable,
  rowBusy,
  rowCwd,
  rowName,
  rowNeedsAttention,
  rowOnScreen,
  rowState,
  rowsOf,
  sessionByKey,
  setListMode,
  setSidebar,
  sidebarRows,
  switcherOrder,
  toast,
  toastLog,
  visibleRows,
  type Row,
} from "./store.svelte";
import {
  activateRow,
  copyAttachCommand,
  createSession,
  isSavedRunning,
  killRow,
  openSettings,
  peekSidebar,
  reconnectHost,
  renameRow,
  savedSessions,
  startSaved,
  toggleAutoHide,
  toggleSidebar,
} from "./actions";
import { terminals } from "./terminals";
import { isLive } from "./hostdot";
import { KEY_NAMES, keyBytes } from "./keynames";
import { ApiError, coerceArgs, type Args, type Param } from "./apiargs";

interface Command {
  name: string;
  group: string;
  description: string;
  params?: Record<string, Param>;
  run: (a: Args) => unknown;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// ---------------------------------------------------------------------------
// Targets: which session or window a command is about.

const TARGET: Param = {
  type: "string",
  description:
    'The session or window: its target key from list_sessions ("host/slug:@3"), a session key ("host/slug"), ' +
    'its name as listed, or its position in the sidebar ("1" is the top). Default: the one on screen.',
};
const HOST_FILTER: Param = { type: "string", description: "Only consider sessions on this host, when a name is used twice." };

function findRow(target: unknown, host?: unknown): Row {
  const t = target === undefined || target === null ? "" : String(target).trim();
  if (!t || t === "active" || t === "current") {
    const r = activeRow();
    if (!r) throw new ApiError("Nothing is on screen; give a target (list_sessions shows them)", 404);
    return r;
  }
  const rows = visibleRows();
  const exact = rows.find((x) => x.key === t);
  if (exact) return exact;
  const ofSession = rows.filter((x) => x.s.key === t);
  if (ofSession.length) return ofSession.find((x) => !x.w || x.w.active) ?? ofSession[0];
  if (/^\d+$/.test(t)) {
    const r = sidebarRows()[Number(t) - 1];
    if (!r) throw new ApiError(`There is no row ${t} in the sidebar`, 404);
    return r;
  }
  const h = host ? String(host) : "";
  const lc = t.toLocaleLowerCase();
  const onHost = rows.filter((x) => !h || x.s.host === h);
  let m = onHost.filter((x) => rowName(x).toLocaleLowerCase() === lc);
  // A tmux session's own name: its current window.
  if (!m.length) m = onHost.filter((x) => x.s.display_name.toLocaleLowerCase() === lc && (!x.w || x.w.active));
  if (m.length > 1) {
    const live = m.filter((x) => !x.s.ended);
    if (live.length === 1) return live[0];
    throw new ApiError(`"${t}" matches ${m.length}: ${m.map((x) => x.key).join(", ")}. Give a host or a target key.`, 409);
  }
  if (m.length === 1) return m[0];
  throw new ApiError(`No session or window "${t}"${h ? ` on ${h}` : ""}. list_sessions shows the targets.`, 404);
}

/** The row again from the latest list (each poll replaces the objects). */
const fresh = (key: string): Row | undefined => visibleRows().find((x) => x.key === key);

function rowInfo(r: Row, position?: number) {
  const st = app.termStatus[r.s.key];
  position ??= sidebarRows().findIndex((x) => x.key === r.key) + 1 || undefined;
  return {
    target: r.key,
    session: r.s.key,
    host: r.s.host,
    name: rowName(r),
    session_name: r.s.display_name,
    window: r.w ? { id: r.w.id, index: r.w.index, active: r.w.active } : null,
    kind: r.w ? r.w.kind : r.s.kind,
    cwd: rowCwd(r),
    /** Claude Code's state from the attention hooks: working, permission, done. */
    state: rowState(r),
    needs_attention: rowNeedsAttention(r),
    /** A program running in place of the shell's prompt. */
    busy: rowBusy(r),
    on_screen: rowOnScreen(r),
    terminal_open: terminals.has(r.s.key),
    terminal_status: st?.status ?? null,
    persistent: r.s.persistent,
    ended: r.s.ended,
    position: position ?? null,
  };
}

function rows(host?: unknown) {
  const all = sidebarRows();
  return all.filter((r) => !host || r.s.host === host).map((r) => rowInfo(r, all.indexOf(r) + 1));
}

function hostSummary(h: HostInfo) {
  const usable = isLive(h) || h.kind === "ephemeral";
  return {
    host: h.alias,
    kind: h.kind,
    os: h.os,
    local: h.local,
    connected: h.connected,
    connecting: h.connecting,
    status: h.status,
    usable,
    dormant: h.dormant,
    needs_login: h.needs_login,
    hooks_installed: h.hooks_installed,
    new_session_kinds: usable ? (h.os === "Windows" ? ["claude", "shell", "cygwin"] : ["claude", "shell"]) : [],
  };
}

/** Runs one of the app's actions, which show their errors as toasts, and
 *  turns an error toast into an API error. */
async function viaUi<T>(f: () => T | Promise<T>): Promise<T> {
  const seq = toastLog.seq;
  const r = await f();
  if (toastLog.seq !== seq && toastLog.last?.error) throw new ApiError(toastLog.last.text, 409);
  return r;
}

/** Makes a row's window current and its terminal connected, shown or not,
 *  so it can take input or be read. Returns the session key. */
async function ready(r: Row, show: boolean): Promise<string> {
  const s = r.s;
  if (s.ended) throw new ApiError(`${r.key} has ended`, 409);
  if (show) {
    await viaUi(() => activateRow(r));
  } else {
    if (r.w && !r.w.active) {
      // tmux shows one window per session at a time: this one, now.
      for (const x of s.windows) x.active = x.id === r.w.id;
      await api.selectWindow(s.host, s.slug, r.w.id);
    }
    if (!terminals.has(s.key)) {
      if (!s.persistent) throw new ApiError(`${r.key} belongs to a previous window and cannot be reached`, 409);
      if (!isReachable(s)) throw new ApiError(`${s.host} is not reachable`, 503);
      terminals.openInBackground(s);
    }
  }
  if (!(await terminals.whenReady(s.key, 20000))) throw new ApiError(`${r.key} did not connect in time`, 504);
  return s.key;
}

/** Waits until a terminal has had no output for `ms`, up to `max`. */
async function quiet(key: string, ms: number, max: number) {
  const until = Date.now() + max;
  while (Date.now() < until && Date.now() - terminals.lastOutput(key) < ms) await sleep(50);
}

const raiseWindow = () => invoke("raise_window").catch(() => {});

const RAISE: Param = { type: "boolean", description: "Also bring the MyTerm window to the front.", default: false };
const SHOW: Param = {
  type: "boolean",
  description: "Put it on screen. Otherwise it is attached out of sight, and what is on screen stays.",
  default: false,
};

async function select(r: Row, raise: unknown) {
  await viaUi(() => activateRow(r));
  if (raise) await raiseWindow();
  return rowInfo(fresh(r.key) ?? r);
}

// ---------------------------------------------------------------------------
// The commands

const commands: Command[] = [
  // --- Discovery and state
  {
    name: "commands",
    group: "discovery",
    description: "This list: every command, its arguments, and how to call them.",
    run: () => catalog(),
  },
  {
    name: "get_state",
    group: "discovery",
    description: "Everything at once: hosts, sessions, what is on screen, the open dialog, sidebar and font.",
    run: () => ({
      on_screen: activeRow()?.key ?? app.active,
      dialog: app.overlay?.kind ?? null,
      list_mode: app.listMode,
      sidebar: { collapsed: app.sidebarCollapsed, auto_hide: app.sidebarAutoHide, showing_over_terminal: app.sidebarPeek },
      font_size: fontSize(),
      needs_attention: visibleRows().filter(rowNeedsAttention).length,
      config_error: app.configError,
      hosts: app.hosts.map(hostSummary),
      sessions: rows(),
    }),
  },
  {
    name: "list_hosts",
    group: "discovery",
    description:
      "The machines in the list. new_session_kinds says what can be started on each now (cygwin on Windows hosts only).",
    run: () => app.hosts.map(hostSummary),
  },
  {
    name: "list_sessions",
    group: "discovery",
    description:
      "Sessions and tmux windows, one row each, in sidebar order. Use a row's target in other commands. " +
      "state is Claude Code's (working, permission, done) where the attention hooks are installed.",
    params: {
      host: { type: "string", description: "Only this host's." },
      attention: { type: "boolean", description: "Only those that need attention (waiting for permission, or finished and not seen)." },
    },
    run: (a) => rows(a.host).filter((r) => !a.attention || r.needs_attention),
  },

  // --- Sessions
  {
    name: "new_session",
    group: "sessions",
    description:
      "Starts a session and puts it on screen, as the New session dialog does. On a tmux host that already has a " +
      "session it becomes a new window in the most recently used one. Returns its target.",
    params: {
      host: { type: "string", required: true, description: "A host from list_hosts, e.g. local." },
      kind: { type: "string", enum: ["claude", "shell", "cygwin"], default: "claude", description: "Claude Code, a plain shell, or Cygwin (Windows hosts)." },
      dir: { type: "string", default: "~", description: "Folder to start in, on that host." },
      name: { type: "string", description: "Its name (the --rc name for Claude). Default: the folder's name, or the kind in the home folder." },
      raise: RAISE,
    },
    run: async (a) => {
      const host = String(a.host);
      const h = hostInfo(host);
      if (!h) throw new ApiError(`Unknown host ${host}; list_hosts shows them`, 404);
      const kind = a.kind as "claude" | "shell" | "cygwin";
      if (kind === "cygwin" && h.os !== "Windows") throw new ApiError(`Cygwin is for Windows hosts; ${host} is ${h.os || "not Windows"}`);
      const dir = String(a.dir).trim() || "~";
      const t = dir.replace(/[\\/]+$/, "");
      const name = a.name ? String(a.name).trim() : t === "" || t === "~" ? kind : basename(t);
      app.menu = null;
      const key = await viaUi(() => createSession(host, dir, name, kind));
      if (!key) throw new ApiError(`Could not start a session on ${host}`, 409);
      if (a.raise) await raiseWindow();
      const s = sessionByKey(key);
      const r = s ? (rowsOf(s).find((x) => !x.w || x.w.active) ?? rowsOf(s)[0]) : undefined;
      return r ? rowInfo(r) : { target: key, session: key, host, name };
    },
  },
  {
    name: "select",
    group: "sessions",
    description: "Puts a session or window on screen, as clicking it in the sidebar does.",
    params: { target: { ...TARGET, required: true }, host: HOST_FILTER, raise: RAISE },
    run: (a) => select(findRow(a.target, a.host), a.raise),
  },
  {
    name: "select_next",
    group: "sessions",
    description: "Puts the next row in the sidebar on screen (wraps around). For a dial or a next button.",
    params: { raise: RAISE },
    run: (a) => step(1, a.raise),
  },
  {
    name: "select_previous",
    group: "sessions",
    description: "Puts the previous row in the sidebar on screen (wraps around).",
    params: { raise: RAISE },
    run: (a) => step(-1, a.raise),
  },
  {
    name: "select_attention",
    group: "sessions",
    description: "Puts the session that most recently started needing attention on screen. Fails (404) when none does.",
    params: { raise: RAISE },
    run: (a) => {
      const r = switcherOrder().find((x) => rowNeedsAttention(x) && !rowOnScreen(x));
      if (!r) throw new ApiError("Nothing needs attention", 404);
      return select(r, a.raise);
    },
  },
  {
    name: "rename",
    group: "sessions",
    description: "Renames a session or tmux window (tmux shows the new name too).",
    params: { target: TARGET, host: HOST_FILTER, name: { type: "string", required: true, description: "The new name." } },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      await viaUi(() => renameRow(r, String(a.name)));
      return { target: r.key, name: String(a.name).trim() };
    },
  },
  {
    name: "kill",
    group: "sessions",
    description: "Ends a tmux window, or a whole session if it has one window or none. What runs in it is stopped.",
    params: { target: { ...TARGET, required: true }, host: HOST_FILTER },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      await viaUi(() => killRow(r));
      return { killed: r.key };
    },
  },
  {
    name: "list_saved",
    group: "sessions",
    description: "Saved sessions ([[saved]] in config.toml): sessions to start again, with the commands typed into them.",
    run: () => savedSessions().map((sv) => ({ ...sv, running: isSavedRunning(sv) })),
  },
  {
    name: "start_saved",
    group: "sessions",
    description: "Starts saved sessions that are not running. With no name, all of them.",
    params: {
      name: { type: "string", description: "The saved session's name." },
      host: { type: "string", description: "Its host, when the name is saved on more than one." },
    },
    run: async (a) => {
      let list = savedSessions();
      if (a.host) list = list.filter((sv) => sv.host === a.host);
      if (a.name) list = list.filter((sv) => sv.name.trim().toLocaleLowerCase() === String(a.name).trim().toLocaleLowerCase());
      if (!list.length) throw new ApiError("No saved session matches; list_saved shows them", 404);
      const already = list.filter(isSavedRunning).map((sv) => sv.name);
      await viaUi(() => startSaved(list));
      return { started: list.filter((sv) => !already.includes(sv.name)).map((sv) => sv.name), already_running: already };
    },
  },
  {
    name: "copy_attach_command",
    group: "sessions",
    description: "The command that attaches a tmux session from an ordinary terminal; also puts it on the clipboard.",
    params: { target: TARGET, host: HOST_FILTER },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      if (!r.s.persistent) throw new ApiError(`${r.key} is not a tmux session`, 409);
      await viaUi(() => copyAttachCommand(r.s));
      return { command: await api.attachCommandText(r.s.host, r.s.slug) };
    },
  },

  // --- Input and output
  {
    name: "send_text",
    group: "input",
    description:
      "Types text into a session as if at the keyboard, then presses Enter unless submit is false. Each newline " +
      "is an Enter; for a multi-line prompt in Claude Code use paste. A tmux window that is not current is made " +
      "current in its session first.",
    params: {
      target: TARGET,
      host: HOST_FILTER,
      text: { type: "string", required: true, description: "What to type." },
      submit: { type: "boolean", default: true, description: "Press Enter after it." },
      paste: { type: "boolean", default: false, description: "Send it as a paste (bracketed when the program asks), so newlines do not submit." },
      show: SHOW,
    },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      const key = await ready(r, !!a.show);
      const text = String(a.text);
      if (a.paste) terminals.pasteText(key, text);
      else if (text) terminals.write(key, text.replace(/\r?\n/g, "\r"));
      if (a.submit) {
        // Enter on its own, so a program does not take it as part of a paste.
        if (text) await sleep(150);
        terminals.write(key, "\r");
      }
      return { target: r.key };
    },
  },
  {
    name: "send_keys",
    group: "input",
    description: `Presses keys in a session, in order. Keys: ${KEY_NAMES}. For Claude Code: Escape interrupts, Shift+Tab changes mode, Up/Down and Enter answer its menus.`,
    params: {
      target: TARGET,
      host: HOST_FILTER,
      keys: { type: "string[]", required: true, description: 'The keys, e.g. ["Ctrl+C"] or ["Down", "Enter"] (comma-separated in a query string).' },
      show: SHOW,
    },
    run: async (a) => {
      const names = a.keys as string[];
      // Check them all before sending any.
      names.forEach((k) => keyBytes(k));
      const r = findRow(a.target, a.host);
      const key = await ready(r, !!a.show);
      for (let i = 0; i < names.length; i++) {
        if (i) await sleep(60); // so Escape then a key is not read as Alt+key
        terminals.write(key, keyBytes(names[i], terminals.appCursorKeys(key)));
      }
      return { target: r.key, sent: names };
    },
  },
  {
    name: "read_screen",
    group: "input",
    description:
      "The text on a session's screen (attaching it out of sight if needed), with the cursor position. tmux " +
      "sessions keep their scrollback on the server, so scrollback adds lines only for other sessions.",
    params: {
      target: TARGET,
      host: HOST_FILTER,
      scrollback: { type: "number", default: 0, description: "Lines from above the screen to include as well." },
    },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      const key = await ready(r, false);
      await quiet(key, 300, 3000);
      return { target: r.key, ...terminals.screen(key, Number(a.scrollback)) };
    },
  },
  {
    name: "wait",
    group: "input",
    description:
      "Waits until a session settles. quiet: no output for quiet_ms. claude_idle: Claude Code is not working " +
      "(needs the attention hooks on that host) and the output is quiet. Returns timed_out and the state reached.",
    params: {
      target: TARGET,
      host: HOST_FILTER,
      until: { type: "string", enum: ["quiet", "claude_idle"], default: "quiet", description: "What to wait for." },
      quiet_ms: { type: "number", default: 1500, description: "How long output must stop for." },
      timeout_s: { type: "number", default: 60, description: "Give up after this long (at most 600)." },
    },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      const key = await ready(r, false);
      const start = Date.now();
      const until = start + Math.min(600, Math.max(1, Number(a.timeout_s))) * 1000;
      const q = Math.max(100, Number(a.quiet_ms));
      for (;;) {
        const cur = fresh(r.key);
        if (!cur || cur.s.ended) return { target: r.key, timed_out: false, ended: true, waited_ms: Date.now() - start };
        const isQuiet = Date.now() - terminals.lastOutput(key) >= q;
        const done = a.until === "quiet" ? isQuiet : isQuiet && rowState(cur) !== "working";
        const timedOut = Date.now() > until;
        if (done || timedOut) {
          return { target: r.key, timed_out: !done, state: rowState(cur), busy: rowBusy(cur), waited_ms: Date.now() - start };
        }
        await sleep(100);
      }
    },
  },

  // --- The terminal on screen (or another)
  {
    name: "paste_clipboard",
    group: "terminal",
    description: "Pastes the clipboard into a session's terminal, as the paste key does (an image is copied to the host first).",
    params: { target: TARGET, host: HOST_FILTER },
    run: async (a) => {
      const r = findRow(a.target, a.host);
      const key = await ready(r, false);
      await terminals.paste(key);
      return { target: r.key };
    },
  },
  {
    name: "clear_terminal",
    group: "terminal",
    description: "Clears the terminal's local scrollback (tmux keeps its own).",
    params: { target: TARGET, host: HOST_FILTER },
    run: (a) => openTerminalAction(a, (k) => terminals.clear(k)),
  },
  {
    name: "reset_terminal_modes",
    group: "terminal",
    description: "Turns off mouse reporting and other input modes a program left on (stops junk like ^[[<35;41;23M).",
    params: { target: TARGET, host: HOST_FILTER },
    run: (a) => openTerminalAction(a, (k) => terminals.resetModes(k)),
  },
  {
    name: "refresh_terminal",
    group: "terminal",
    description: "Attaches a tmux session again with a fresh terminal, for a garbled screen.",
    params: { target: TARGET, host: HOST_FILTER },
    run: (a) => {
      const r = findRow(a.target, a.host);
      if (!r.s.persistent) throw new ApiError(`${r.key} is not a tmux session`, 409);
      terminals.refresh(r.s.key);
      return { target: r.key };
    },
  },
  {
    name: "zoom",
    group: "terminal",
    description: "Terminal font size, as Ctrl+= / Ctrl+- / Ctrl+0.",
    params: { step: { type: "string", enum: ["in", "out", "reset"], required: true, description: "Larger, smaller, or the configured size." } },
    run: (a) => {
      terminals.zoom(a.step === "in" ? 1 : a.step === "out" ? -1 : 0);
      return { font_size: fontSize() };
    },
  },

  // --- Hosts
  {
    name: "reconnect_host",
    group: "hosts",
    description: "Connects a host again, or for the first time if auto-connect is off.",
    params: { host: { type: "string", required: true, description: "A host from list_hosts." } },
    run: async (a) => {
      if (!hostInfo(String(a.host))) throw new ApiError(`Unknown host ${a.host}`, 404);
      await viaUi(() => reconnectHost(String(a.host)));
      return hostSummary(hostInfo(String(a.host))!);
    },
  },
  {
    name: "login_host",
    group: "hosts",
    description: "Opens an interactive ssh login on screen, for a host that needs a passphrase or a host-key answer.",
    params: { host: { type: "string", required: true, description: "A host from list_hosts." } },
    run: (a) => {
      const h = hostInfo(String(a.host));
      if (!h) throw new ApiError(`Unknown host ${a.host}`, 404);
      if (h.local) throw new ApiError("The local machine needs no login");
      app.overlay = null;
      terminals.openLogin(h.alias);
      return { on_screen: `login:${h.alias}` };
    },
  },

  // --- The window and its parts
  {
    name: "open_dialog",
    group: "ui",
    description:
      "Opens a dialog for a person to use: switcher, palette, new_session (kind, host preset), hosts, rename and " +
      "save (target), hooks (host, install), settings (the in-app settings editor).",
    params: {
      dialog: {
        type: "string",
        required: true,
        enum: ["switcher", "palette", "new_session", "hosts", "rename", "save", "hooks", "settings"],
        description: "Which one.",
      },
      kind: { type: "string", enum: ["claude", "shell"], description: "new_session: preselected kind." },
      host: { type: "string", description: "new_session, hosts, hooks: the host." },
      target: TARGET,
      install: { type: "boolean", default: true, description: "hooks: install (true) or uninstall (false)." },
      raise: RAISE,
    },
    run: async (a) => {
      app.menu = null;
      app.termMenu = null;
      app.sidebarPeek = false;
      const host = a.host ? String(a.host) : undefined;
      if (host && !hostInfo(host)) throw new ApiError(`Unknown host ${host}`, 404);
      switch (a.dialog) {
        case "switcher":
        case "palette":
        case "settings":
          app.overlay = { kind: a.dialog };
          break;
        case "new_session":
          app.overlay = { kind: "new", sessionKind: a.kind as "claude" | "shell" | undefined, host };
          break;
        case "hosts":
          app.overlay = { kind: "hosts", host };
          break;
        case "rename":
          app.overlay = { kind: "rename", row: findRow(a.target) };
          break;
        case "save":
          app.overlay = { kind: "save", row: findRow(a.target) };
          break;
        case "hooks":
          if (!host) throw new ApiError("hooks needs a host");
          app.overlay = { kind: "hooks", host, install: a.install !== false };
          break;
      }
      if (a.raise) await raiseWindow();
      return { dialog: a.dialog };
    },
  },
  {
    name: "close_dialog",
    group: "ui",
    description: "Closes whatever dialog or menu is open, as Escape does.",
    run: () => {
      const was = app.overlay?.kind ?? null;
      app.overlay = null;
      app.menu = null;
      app.termMenu = null;
      terminals.focusActive();
      return { closed: was };
    },
  },
  {
    name: "set_list_mode",
    group: "ui",
    description: "How the sidebar lists sessions.",
    params: { mode: { type: "string", enum: ["machine", "name", "recent"], required: true, description: "Group by machine, sort by name, or by most recent." } },
    run: (a) => {
      setListMode(a.mode as ListMode);
      return { list_mode: app.listMode };
    },
  },
  {
    name: "sidebar",
    group: "ui",
    description:
      "The sidebar: toggle (as Ctrl+Shift+B), dock, collapse, peek (show over the terminal, or put away), " +
      "auto_hide_on, auto_hide_off.",
    params: {
      action: {
        type: "string",
        required: true,
        enum: ["toggle", "dock", "collapse", "peek", "auto_hide_on", "auto_hide_off"],
        description: "What to do.",
      },
    },
    run: (a) => {
      switch (a.action) {
        case "toggle":
          toggleSidebar();
          break;
        case "dock":
        case "collapse":
          if (app.sidebarAutoHide) toggleAutoHide();
          app.sidebarPeek = false;
          setSidebar(a.action === "collapse");
          setTimeout(() => terminals.fitActive(), 50);
          break;
        case "peek":
          peekSidebar();
          break;
        case "auto_hide_on":
        case "auto_hide_off":
          if (app.sidebarAutoHide !== (a.action === "auto_hide_on")) toggleAutoHide();
          break;
      }
      return { collapsed: app.sidebarCollapsed, auto_hide: app.sidebarAutoHide, showing_over_terminal: app.sidebarPeek };
    },
  },
  {
    name: "toast",
    group: "ui",
    description: "Shows a short message at the bottom of the window.",
    params: {
      text: { type: "string", required: true, description: "The message." },
      error: { type: "boolean", default: false, description: "Show it as an error (red, longer)." },
    },
    run: (a) => {
      toast(String(a.text), !!a.error);
      return {};
    },
  },
  {
    name: "focus_window",
    group: "ui",
    description: "Brings the MyTerm window to the front, restoring it if minimised.",
    run: async () => {
      await raiseWindow();
      terminals.focusActive();
      return {};
    },
  },
  {
    name: "open_settings",
    group: "ui",
    description: "Opens config.toml in the default editor (on Android, the in-app editor).",
    run: () => viaUi(() => openSettings()).then(() => ({})),
  },
];

async function step(dir: 1 | -1, raise: unknown) {
  const list = sidebarRows();
  if (!list.length) throw new ApiError("There are no sessions", 404);
  const i = list.findIndex(rowOnScreen);
  const next = i < 0 ? (dir > 0 ? 0 : list.length - 1) : (i + dir + list.length) % list.length;
  return select(list[next], raise);
}

/** Menu actions that work on a terminal already open in this window. */
function openTerminalAction(a: Args, f: (key: string) => void) {
  const r = findRow(a.target, a.host);
  if (!terminals.has(r.s.key)) throw new ApiError(`${r.key} has no terminal open`, 409);
  f(r.s.key);
  return { target: r.key };
}

const byName = new Map(commands.map((c) => [c.name, c]));

function catalog() {
  return {
    about:
      "MyTerm control API. Call POST /api/<name> with a JSON object of arguments, or GET /api/<name>?arg=value. " +
      'Send "Authorization: Bearer <token>" (or ?token=); GET / says where the token is. Answers are ' +
      '{"ok": true, "result": ...} or {"ok": false, "error": "..."}.',
    targets: TARGET.description,
    commands: commands.map(({ name, group, description, params }) => ({ name, group, description, params: params ?? {} })),
  };
}

/** Runs one command; exported for tests. */
export async function dispatch(name: string, raw: Args): Promise<unknown> {
  const cmd = byName.get(name);
  if (!cmd) throw new ApiError(`Unknown command "${name}". GET /api/commands lists them.`, 404);
  return await cmd.run(coerceArgs(cmd, raw ?? {}));
}

export const commandNames = () => commands.map((c) => c.name);

/** Answers the backend's api-request events. */
export function startRemote(): Promise<UnlistenFn> {
  return listen<{ id: number; command: string; args: Args }>("api-request", async (ev) => {
    const { id, command, args } = ev.payload;
    let reply: { result: unknown; error: string | null; status: number | null };
    try {
      reply = { result: (await dispatch(command, args)) ?? null, error: null, status: null };
    } catch (e) {
      reply = { result: null, error: e instanceof Error ? e.message : String(e), status: e instanceof ApiError ? e.status : 500 };
    }
    invoke("api_reply", { id, ...reply }).catch(() => {});
  });
}
