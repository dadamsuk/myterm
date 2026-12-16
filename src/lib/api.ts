import { invoke, Channel } from "@tauri-apps/api/core";

export interface Keys {
  switcher: string;
  palette: string;
  new_session: string;
  copy: string;
  paste: string;
  toggle_sidebar: string;
  peek_sidebar: string;
  global_new_local: string;
}

/** One `[[host]]` entry in config.toml. */
export interface HostEntry {
  name: string;
  auto_connect: boolean;
}

/** `[hosts.<alias>]` in config.toml. */
export interface HostOverride {
  tmux_path?: string | null;
  mouse?: boolean | null;
  transport?: string | null;
  address?: string | null;
  user?: string | null;
  port?: number | null;
}

/** One `[[saved]]` entry in config.toml: a session to start again later. */
export interface SavedSession {
  name: string;
  host: string;
  kind: "claude" | "shell";
  cwd: string;
  /** Typed in turn, each after the previous one's output settles. */
  commands: string[];
  /** Started when myterm starts, unless one of that name is running. */
  autostart: boolean;
}

export interface Config {
  font_family: string;
  font_size: number;
  line_height: number;
  ui_scale: number;
  theme: Record<string, string>;
  keys: Keys;
  host?: HostEntry[];
  local_alias: string | null;
  hide_tmux_status: boolean;
  max_open_sessions: number;
  pin_attention: boolean;
  notify_permission: boolean;
  mouse: boolean;
  local_shell: string | null;
  saved?: SavedSession[];
  hosts?: Record<string, HostOverride>;
  /** The control API (spec 16). */
  api: { enabled: boolean; port: number };
}

export interface HostInfo {
  alias: string;
  kind: "tmux" | "keeper" | "ephemeral" | "unavailable";
  connected: boolean;
  connecting: boolean;
  status: string;
  needs_login: boolean;
  os: string;
  tmux: string | null;
  tmux_version: string | null;
  home: string | null;
  auto_connect: boolean;
  /** Not connected because auto_connect is off; reconnectHost connects it. */
  dormant: boolean;
  local: boolean;
  win_powershell: boolean;
  hooks_installed: boolean;
  user: string | null;
  /** Reached with the built-in SSH client (spec 14.4). */
  builtin: boolean;
}

export interface Session {
  key: string;
  host: string;
  slug: string;
  display_name: string;
  kind: "claude" | "shell";
  cwd: string;
  state: "working" | "permission" | "done" | null;
  state_at: number;
  created: number;
  last_attached: number;
  attached: number;
  persistent: boolean;
  ephemeral_id: number | null;
  ended: boolean;
  /** The program running in place of the shell's prompt, if any (not Claude). */
  busy: string | null;
  /** tmux windows ordered by index; empty for ephemeral sessions. */
  windows: Window[];
}

export interface Window {
  /** tmux window id, e.g. "@3". */
  id: string;
  index: number;
  name: string;
  /** The session's current window. */
  active: boolean;
  kind: "claude" | "shell";
  cwd: string;
  state: "working" | "permission" | "done" | null;
  state_at: number;
  /** The program running in place of the shell's prompt, if any (not Claude). */
  busy: string | null;
}

export interface Snapshot {
  hosts: HostInfo[];
  sessions: Session[];
}

export interface UiState {
  last_viewed: Record<string, number>;
  known_folders: Record<string, Record<string, number>>;
  list_mode: ListMode;
  sidebar_width: number;
  sidebar_collapsed: boolean;
  sidebar_auto_hide: boolean;
  font_zoom: number;
  /** Session keys of the open terminals, most recently shown first. */
  open_sessions?: string[];
  /** The row on screen: a session key, or "host/slug:@id" for a tmux window. */
  active_row?: string | null;
}

export type ListMode = "machine" | "name" | "recent";

export interface Boot {
  config: Config;
  config_error: string | null;
  state: UiState;
  snapshot: Snapshot;
  platform: "windows" | "macos" | "linux";
}

export interface FileChange {
  path: string;
  before: string;
  after: string;
}

export interface HookPlan {
  host: string;
  install: boolean;
  files: FileChange[];
}

export type PtyMessage = ArrayBuffer | { exit: number };

export const api = {
  boot: () => invoke<Boot>("boot"),
  attach: (host: string, slug: string, cols: number, rows: number, channel: Channel<PtyMessage>) =>
    invoke<number>("attach", { host, slug, cols, rows, channel }),
  openLogin: (host: string, cols: number, rows: number, channel: Channel<PtyMessage>) =>
    invoke<number>("open_login", { host, cols, rows, channel }),
  startEphemeral: (
    host: string,
    dir: string,
    name: string,
    kind: string,
    cols: number,
    rows: number,
    channel: Channel<PtyMessage>,
  ) => invoke<{ key: string; pty: number; input: string }>("start_ephemeral", { host, dir, name, kind, cols, rows, channel }),
  write: (id: number, data: string) => invoke<void>("pty_write", { id, data }),
  resize: (id: number, cols: number, rows: number) => invoke<void>("pty_resize", { id, cols, rows }),
  ack: (id: number, bytes: number) => invoke<void>("pty_ack", { id, bytes }),
  close: (id: number) => invoke<void>("pty_close", { id }),
  createSession: (host: string, dir: string, name: string, kind: string) =>
    invoke<string>("create_session", { host, dir, name, kind }),
  renameSession: (host: string, slug: string, name: string) => invoke<void>("rename_session", { host, slug, name }),
  killSession: (host: string, slug: string) => invoke<void>("kill_session", { host, slug }),
  createWindow: (host: string, slug: string, dir: string, name: string, kind: string) =>
    invoke<string>("create_window", { host, slug, dir, name, kind }),
  renameWindow: (host: string, slug: string, window: string, name: string) =>
    invoke<void>("rename_window", { host, slug, window, name }),
  killWindow: (host: string, slug: string, window: string) => invoke<void>("kill_window", { host, slug, window }),
  selectWindow: (host: string, slug: string, window: string) =>
    invoke<void>("select_window", { host, slug, window }),
  completePath: (host: string, prefix: string) => invoke<string[]>("complete_path", { host, prefix }),
  pasteImage: (host: string) => invoke<string | null>("paste_image", { host }),
  dropFiles: (host: string, paths: string[]) => invoke<string[]>("drop_files", { host, paths }),
  attachCommandText: (host: string, slug: string) => invoke<string>("attach_command_text", { host, slug }),
  reconnectHost: (host: string) => invoke<void>("reconnect_host", { host }),
  setHosts: (hosts: HostEntry[]) => invoke<void>("set_hosts", { hosts }),
  setHostDetails: (host: string, address: string | null, user: string | null, port: number | null) =>
    invoke<void>("set_host_details", { host, address, user, port }),
  forgetHostKey: (host: string) => invoke<void>("forget_host_key", { host }),
  builtinPublicKey: () => invoke<string>("builtin_public_key"),
  setSaved: (saved: SavedSession[]) => invoke<void>("set_saved", { saved }),
  sshAliases: () => invoke<string[]>("ssh_aliases"),
  hooksPlan: (host: string, install: boolean) => invoke<HookPlan>("hooks_plan", { host, install }),
  hooksApply: (host: string, install: boolean) => invoke<void>("hooks_apply", { host, install }),
  markViewed: (key: string) => invoke<void>("mark_viewed", { key }),
  setUiState: (s: {
    listMode?: ListMode;
    sidebarWidth?: number;
    sidebarCollapsed?: boolean;
    sidebarAutoHide?: boolean;
    fontZoom?: number;
    openSessions?: string[];
    /** "" for nothing on screen. */
    activeRow?: string;
  }) => invoke<void>("set_ui_state", s),
  getState: () => invoke<UiState>("get_state"),
  configPath: () => invoke<string>("config_path"),
  openConfig: () => invoke<void>("open_config"),
  readConfigText: () => invoke<string>("read_config_text"),
  writeConfigText: (text: string) => invoke<void>("write_config_text", { text }),
  openSshConfig: () => invoke<void>("open_ssh_config"),
  quit: () => invoke<void>("quit"),
};

export { Channel };
