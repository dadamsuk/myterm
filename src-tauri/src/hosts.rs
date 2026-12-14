//! Hosts, their channels, discovery polling, and session operations.

use crate::channel::{self, q, Channel, Probe, Target, Via};
use crate::config::{self, now_secs, Config, State};
use crate::hooks;
use crate::keeper::client::KeeperConn;
use crate::keeper::KSession;
use crate::pty::{PtyManager, Spawn};
use crate::sshlib;
use crate::sshconfig;
use crate::tmux::{self, ListResult, Session};
use anyhow::{anyhow, bail, Result};
use portable_pty::CommandBuilder;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tauri::ipc::{Channel as IpcChannel, InvokeResponseBody};
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;

pub const LOCAL: &str = "local";
const BACKOFF: &[u64] = &[1, 2, 5, 10, 30];
const CMD_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct HostInfo {
    pub alias: String,
    /// "tmux" | "keeper" | "ephemeral" | "unavailable"
    pub kind: String,
    pub connected: bool,
    pub connecting: bool,
    pub status: String,
    pub needs_login: bool,
    pub os: String,
    pub tmux: Option<String>,
    pub tmux_version: Option<String>,
    pub home: Option<String>,
    /// Remote login name, from the bootstrap.
    pub user: Option<String>,
    /// From the host list: connect when the app starts.
    pub auto_connect: bool,
    /// Not connected yet because auto_connect is off; a click connects.
    pub dormant: bool,
    pub local: bool,
    pub win_powershell: bool,
    pub hooks_installed: bool,
    /// Reached with the built-in SSH client (14.4).
    pub builtin: bool,
}

pub struct Host {
    pub alias: String,
    pub is_local: bool,
    pub info: Mutex<HostInfo>,
    pub channel: Mutex<Option<Arc<Channel>>>,
    /// Control connection to a Windows keeper (14.1), when the host has one.
    pub keeper: Mutex<Option<Arc<KeeperConn>>>,
    /// Remote keeper hosts: the shell words that run myterm-cli there.
    pub keeper_cli: Mutex<Option<String>>,
    pub sessions: Mutex<Vec<Session>>,
    pub wake: Notify,
    pub removed: AtomicBool,
    /// False until the host should connect: at start for auto_connect hosts,
    /// otherwise on the first reconnect (a click).
    pub activated: AtomicBool,
}

#[derive(Clone, Debug)]
pub struct Ephemeral {
    pub id: u64,
    pub host: String,
    pub name: String,
    pub dir: String,
    pub kind: String,
    pub created: i64,
    pub ended: bool,
    pub state: Option<String>,
    pub state_at: i64,
}

impl Ephemeral {
    fn to_session(&self) -> Session {
        let slug = format!("~eph-{}", self.id);
        Session {
            key: format!("{}/{}", self.host, slug),
            host: self.host.clone(),
            slug,
            display_name: self.name.clone(),
            kind: self.kind.clone(),
            cwd: self.dir.clone(),
            state: self.state.clone(),
            state_at: self.state_at,
            created: self.created,
            last_attached: self.created,
            attached: 1,
            persistent: false,
            ephemeral_id: Some(self.id),
            ended: self.ended,
            busy: None,
            windows: vec![],
        }
    }
}

#[derive(Serialize, Clone)]
pub struct Snapshot {
    pub hosts: Vec<HostInfo>,
    pub sessions: Vec<Session>,
}

pub struct App {
    pub handle: AppHandle,
    pub config: RwLock<Config>,
    pub config_error: Mutex<Option<String>>,
    pub state: Mutex<State>,
    pub state_dirty: AtomicBool,
    pub hosts: Mutex<Vec<Arc<Host>>>,
    pub ephemerals: Mutex<Vec<Ephemeral>>,
    pub ptys: Arc<PtyManager>,
    next_eph: AtomicU64,
}

fn local_is_windows() -> bool {
    cfg!(windows)
}

impl App {
    pub fn new(handle: AppHandle) -> Arc<App> {
        let (cfg, err) = config::load_config();
        let base = (now_secs() as u64) * 1000;
        Arc::new(App {
            handle,
            config: RwLock::new(cfg),
            config_error: Mutex::new(err),
            state: Mutex::new(config::load_state()),
            state_dirty: AtomicBool::new(false),
            hosts: Mutex::new(vec![]),
            ephemerals: Mutex::new(vec![]),
            ptys: Arc::new(PtyManager::default()),
            next_eph: AtomicU64::new(base),
        })
    }

    pub fn cfg(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    pub fn mark_state_dirty(&self) {
        self.state_dirty.store(true, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> Snapshot {
        let hosts = self.hosts.lock().unwrap().clone();
        let mut infos = vec![];
        let mut sessions = vec![];
        for h in &hosts {
            infos.push(h.info.lock().unwrap().clone());
            sessions.extend(h.sessions.lock().unwrap().iter().cloned());
        }
        sessions.extend(self.ephemerals.lock().unwrap().iter().map(Ephemeral::to_session));
        Snapshot { hosts: infos, sessions }
    }

    pub fn emit_snapshot(&self) {
        let _ = self.handle.emit("snapshot", self.snapshot());
    }

    pub fn host(&self, alias: &str) -> Result<Arc<Host>> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| h.alias == alias)
            .cloned()
            .ok_or_else(|| anyhow!("unknown host {alias}"))
    }

    /// The host list from config.toml. On first run it is built from
    /// ~/.ssh/config (honouring the old `hidden_hosts` and `# myterm: ignore`)
    /// and written back, so from then on config.toml alone decides.
    fn host_list(&self) -> Vec<config::HostEntry> {
        let mut list = self.host_list_inner();
        // No local sessions on Android: no /bin/sh to speak of, and no tmux.
        if cfg!(target_os = "android") {
            list.retain(|e| e.name != LOCAL);
        }
        list
    }

    fn host_list_inner(&self) -> Vec<config::HostEntry> {
        let cfg = self.cfg();
        if let Some(list) = cfg.host_list {
            return config::clean_hosts(list);
        }
        let parsed = sshconfig::parse();
        let mut list = vec![config::HostEntry { name: LOCAL.into(), auto_connect: true }];
        for h in parsed.hosts {
            if h == LOCAL || Some(&h) == cfg.local_alias.as_ref() || cfg.hidden_hosts.contains(&h) || parsed.ignored.contains(&h) {
                continue;
            }
            list.push(config::HostEntry { name: h, auto_connect: true });
        }
        let list = config::clean_hosts(list);
        if config::write_hosts(&list).is_ok() {
            let mut c = self.config.write().unwrap();
            c.host_list = Some(list.clone());
            c.hidden_hosts.clear();
        }
        list
    }

    /// Replaces the host list (from the Hosts dialog) and applies it.
    pub fn set_hosts(self: &Arc<Self>, list: Vec<config::HostEntry>) -> Result<()> {
        let list = config::clean_hosts(list);
        config::write_hosts(&list)?;
        self.config.write().unwrap().host_list = Some(list);
        self.sync_hosts();
        Ok(())
    }

    /// Aliases in ~/.ssh/config, for suggestions when adding a host.
    pub fn ssh_aliases(&self) -> Vec<String> {
        sshconfig::parse().hosts
    }

    /// Applies the host list: starts, stops and reorders host tasks.
    /// Returns the ssh config files, for the watcher.
    pub fn sync_hosts(self: &Arc<Self>) -> Vec<std::path::PathBuf> {
        let list = self.host_list();
        let mut hosts = self.hosts.lock().unwrap();
        hosts.retain(|h| {
            let keep = list.iter().any(|e| e.name == h.alias);
            if !keep {
                h.removed.store(true, Ordering::SeqCst);
                if let Some(c) = h.channel.lock().unwrap().take() {
                    c.kill();
                }
                if let Some(k) = h.keeper.lock().unwrap().take() {
                    k.kill();
                }
                h.wake.notify_one();
            }
            keep
        });
        let mut ordered = vec![];
        let mut starting = 0u64;
        for e in &list {
            let alias = &e.name;
            if let Some(h) = hosts.iter().find(|h| &h.alias == alias) {
                let wake = {
                    let mut i = h.info.lock().unwrap();
                    i.auto_connect = e.auto_connect;
                    // Turning auto-connect on also connects now.
                    e.auto_connect && !h.activated.swap(true, Ordering::SeqCst)
                };
                if wake {
                    h.wake.notify_one();
                }
                ordered.push(h.clone());
                continue;
            }
            let is_local = alias == LOCAL;
            let h = Arc::new(Host {
                alias: alias.clone(),
                is_local,
                info: Mutex::new(HostInfo {
                    alias: alias.clone(),
                    kind: "unavailable".into(),
                    connecting: e.auto_connect,
                    status: if e.auto_connect { "connecting".into() } else { "not connected".into() },
                    auto_connect: e.auto_connect,
                    dormant: !e.auto_connect,
                    local: is_local,
                    user: if is_local { std::env::var("USERNAME").or_else(|_| std::env::var("USER")).ok() } else { None },
                    ..Default::default()
                }),
                channel: Mutex::new(None),
                keeper: Mutex::new(None),
                keeper_cli: Mutex::new(None),
                sessions: Mutex::new(vec![]),
                wake: Notify::new(),
                removed: AtomicBool::new(false),
                activated: AtomicBool::new(e.auto_connect),
            });
            let app = self.clone();
            let hh = h.clone();
            // Stagger first connections so a dozen ssh handshakes don't start at once.
            let delay = Duration::from_millis(200 * starting);
            if e.auto_connect {
                starting += 1;
            }
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(delay).await;
                host_task(app, hh).await
            });
            ordered.push(h);
        }
        *hosts = ordered;
        drop(hosts);
        self.emit_snapshot();
        sshconfig::parse().files
    }

    fn set_info(&self, h: &Host, f: impl FnOnce(&mut HostInfo)) {
        let changed = {
            let mut i = h.info.lock().unwrap();
            let before = i.clone();
            f(&mut i);
            *i != before
        };
        if changed {
            self.emit_snapshot();
        }
    }

    fn remember_folders(&self, host: &str, sessions: &[Session]) {
        let mut st = self.state.lock().unwrap();
        let folders = st.known_folders.entry(host.to_string()).or_default();
        let mut dirty = false;
        for s in sessions {
            if s.cwd.is_empty() {
                continue;
            }
            let t = s.last_attached.max(s.created);
            let e = folders.entry(s.cwd.clone()).or_insert_with(|| {
                dirty = true;
                t
            });
            if t > *e {
                *e = t;
                dirty = true;
            }
        }
        drop(st);
        if dirty {
            self.mark_state_dirty();
        }
    }

    pub fn touch_folder(&self, host: &str, dir: &str) {
        self.state
            .lock()
            .unwrap()
            .known_folders
            .entry(host.to_string())
            .or_default()
            .insert(dir.to_string(), now_secs());
        self.mark_state_dirty();
    }

    // ---------- channel helpers ----------

    fn builtin(&self, alias: &str) -> bool {
        cfg!(target_os = "android")
            || self.cfg().hosts.get(alias).and_then(|o| o.transport.as_deref()) == Some("builtin")
    }

    /// How to reach a remote host.
    async fn via(&self, alias: &str) -> Result<Via> {
        if !self.builtin(alias) {
            return Ok(Via::System(alias.to_string()));
        }
        let o = self.cfg().hosts.get(alias).cloned().unwrap_or_default();
        Ok(Via::Builtin(sshlib::resolve(alias, o.address.as_deref(), o.user.as_deref(), o.port).await?))
    }

    /// An interactive terminal on a remote host: `remote` run there, or its
    /// login shell when None.
    async fn remote_term(&self, host: &str, remote: Option<String>) -> Result<Spawn> {
        Ok(match self.via(host).await? {
            Via::Builtin(dest) => Spawn::Builtin { dest, cmd: remote },
            Via::System(_) => {
                let mut c = CommandBuilder::new("ssh");
                if remote.is_some() {
                    c.arg("-t");
                    c.args(channel::SSH_OPTS);
                }
                c.arg(host);
                if let Some(r) = remote {
                    c.arg(r);
                }
                term_env(&mut c);
                Spawn::Local(c)
            }
        })
    }

    fn chan(&self, h: &Host) -> Result<Arc<Channel>> {
        h.channel
            .lock()
            .unwrap()
            .clone()
            .filter(|c| !c.is_dead())
            .ok_or_else(|| anyhow!("{} is not connected", h.alias))
    }

    fn keeper_of(&self, h: &Host) -> Option<Arc<KeeperConn>> {
        h.keeper.lock().unwrap().clone().filter(|k| !k.is_dead())
    }

    fn tmux_of(&self, h: &Host) -> Result<String> {
        h.info.lock().unwrap().tmux.clone().ok_or_else(|| anyhow!("no tmux on {}", h.alias))
    }

    async fn run(&self, h: &Host, script: &str) -> Result<String> {
        let r = self.chan(h)?.run(script, CMD_TIMEOUT).await?;
        if r.code != 0 {
            bail!("{}", if r.out.trim().is_empty() { format!("exit {}", r.code) } else { r.out.trim().to_string() });
        }
        Ok(r.out)
    }

    /// Re-polls a host right away so the list reflects a change without waiting.
    async fn refresh(&self, h: &Host) {
        if let Some(k) = self.keeper_of(h) {
            if let Ok(list) = k.list().await {
                *h.sessions.lock().unwrap() = list.iter().map(|s| keeper_session(&h.alias, s)).collect();
                self.emit_snapshot();
            }
            return;
        }
        if let (Ok(c), Ok(t)) = (self.chan(h), self.tmux_of(h)) {
            if let Ok(r) = c.run(&tmux::list_script(&t), CMD_TIMEOUT).await {
                if let ListResult::Sessions(s) = tmux::parse_list(&h.alias, r.code, &r.out) {
                    *h.sessions.lock().unwrap() = s;
                    self.emit_snapshot();
                }
            }
        }
    }

    // ---------- session operations ----------

    pub async fn create_session(&self, host: &str, dir: &str, name: &str, kind: &str) -> Result<String> {
        let h = self.host(host)?;
        if let Some(k) = self.keeper_of(&h) {
            let shell = if h.is_local { self.cfg().local_shell } else { None };
            let req = serde_json::json!({ "op": "create", "name": name, "kind": kind, "cwd": dir.trim(), "shell": shell });
            let v = k.request(req, CMD_TIMEOUT).await?;
            let id = v["id"].as_str().ok_or_else(|| anyhow!("create failed"))?.to_string();
            if !dir.trim().is_empty() {
                self.touch_folder(host, dir.trim());
            }
            self.refresh(&h).await;
            return Ok(id);
        }
        let home = h.info.lock().unwrap().home.clone().unwrap_or_default();
        let dir = tmux::expand_home(dir.trim(), &home);
        let dir = if dir.is_empty() { home.clone() } else { dir };
        let t = self.tmux_of(&h)?;
        let cfg = self.cfg();
        let out = self.run(&h, &tmux::create_script(&t, name, &dir, kind, cfg.hide_tmux_status)).await?;
        let slug = out
            .lines()
            .find_map(|l| l.strip_prefix("SLUG="))
            .map(str::to_string)
            .ok_or_else(|| anyhow!("create failed: {out}"))?;
        self.touch_folder(host, &dir);
        self.refresh(&h).await;
        Ok(slug)
    }

    /// Adds a window to an existing tmux session; returns the window id.
    pub async fn create_window(&self, host: &str, slug: &str, dir: &str, name: &str, kind: &str) -> Result<String> {
        let h = self.host(host)?;
        let home = h.info.lock().unwrap().home.clone().unwrap_or_default();
        let dir = tmux::expand_home(dir.trim(), &home);
        let dir = if dir.is_empty() { home.clone() } else { dir };
        let t = self.tmux_of(&h)?;
        let out = self.run(&h, &tmux::new_window_script(&t, slug, name, &dir, kind)).await?;
        let id = out
            .lines()
            .find_map(|l| l.strip_prefix("WIN="))
            .filter(|s| s.starts_with('@'))
            .map(str::to_string)
            .ok_or_else(|| anyhow!("new window failed: {out}"))?;
        self.touch_folder(host, &dir);
        self.refresh(&h).await;
        Ok(id)
    }

    pub async fn rename_window(&self, host: &str, slug: &str, window_id: &str, name: &str) -> Result<()> {
        let h = self.host(host)?;
        let t = self.tmux_of(&h)?;
        self.run(&h, &tmux::rename_window_script(&t, slug, window_id, name)).await?;
        self.refresh(&h).await;
        Ok(())
    }

    pub async fn kill_window(&self, host: &str, slug: &str, window_id: &str) -> Result<()> {
        let h = self.host(host)?;
        let t = self.tmux_of(&h)?;
        self.run(&h, &tmux::kill_window_script(&t, slug, window_id)).await?;
        self.refresh(&h).await;
        Ok(())
    }

    pub async fn rename_session(&self, host: &str, slug: &str, name: &str) -> Result<()> {
        if let Some(id) = slug.strip_prefix("~eph-").and_then(|s| s.parse::<u64>().ok()) {
            if let Some(e) = self.ephemerals.lock().unwrap().iter_mut().find(|e| e.id == id) {
                e.name = name.to_string();
            }
            self.emit_snapshot();
            return Ok(());
        }
        let h = self.host(host)?;
        if let Some(k) = self.keeper_of(&h) {
            k.request(serde_json::json!({ "op": "rename", "id": slug, "name": name }), CMD_TIMEOUT).await?;
            self.refresh(&h).await;
            return Ok(());
        }
        let t = self.tmux_of(&h)?;
        self.run(&h, &tmux::rename_script(&t, slug, name)).await?;
        self.refresh(&h).await;
        Ok(())
    }

    pub async fn kill_session(&self, host: &str, slug: &str) -> Result<()> {
        if let Some(id) = slug.strip_prefix("~eph-").and_then(|s| s.parse::<u64>().ok()) {
            self.ephemerals.lock().unwrap().retain(|e| e.id != id);
            remove_eph_state_file(id);
            self.emit_snapshot();
            return Ok(()); // the frontend closes the PTY
        }
        let h = self.host(host)?;
        if let Some(k) = self.keeper_of(&h) {
            k.request(serde_json::json!({ "op": "kill", "id": slug }), CMD_TIMEOUT).await?;
            // The keeper drops the session once its process has exited.
            tokio::time::sleep(Duration::from_millis(200)).await;
            self.refresh(&h).await;
            return Ok(());
        }
        let t = self.tmux_of(&h)?;
        self.run(&h, &tmux::kill_script(&t, slug)).await?;
        self.refresh(&h).await;
        Ok(())
    }

    /// Makes a window the session's current one; every attached client follows.
    pub async fn select_window(&self, host: &str, slug: &str, window_id: &str) -> Result<()> {
        let h = self.host(host)?;
        let t = self.tmux_of(&h)?;
        self.run(&h, &tmux::select_window_script(&t, slug, window_id)).await?;
        self.refresh(&h).await;
        Ok(())
    }

    pub async fn complete_path(&self, host: &str, prefix: &str) -> Result<Vec<String>> {
        let h = self.host(host)?;
        if h.is_local && local_is_windows() {
            return Ok(complete_local(prefix));
        }
        let home = h.info.lock().unwrap().home.clone().unwrap_or_default();
        let expanded = tmux::expand_home(prefix, &home);
        let out = self.run(&h, &tmux::complete_script(&expanded)).await.unwrap_or_default();
        // Show results the way they were typed (keep a leading ~).
        let tilde = prefix.starts_with('~') && !home.is_empty();
        Ok(out
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                if tilde && l.starts_with(&home) {
                    format!("~{}", &l[home.len()..])
                } else {
                    l.to_string()
                }
            })
            .collect())
    }

    pub fn attach_command_text(&self, host: &str, slug: &str) -> Result<String> {
        let h = self.host(host)?;
        if h.info.lock().unwrap().kind == "keeper" {
            return Ok(if h.is_local {
                let argv: Vec<String> = local_cli_argv().iter().map(|a| format!("\"{a}\"")).collect();
                format!("{} attach {slug}", argv.join(" "))
            } else {
                let cli = h.keeper_cli.lock().unwrap().clone().unwrap_or_default();
                format!("ssh -t {host} {}", q(&format!("{cli} attach {slug}")))
            });
        }
        let t = self.tmux_of(&h)?;
        let inner = format!("{} attach-session -t {}", q(&t), q(&format!("={slug}")));
        Ok(if h.is_local { inner } else { format!("ssh -t {host} {}", q(&inner)) })
    }

    /// Builds the PTY command that attaches to a tmux session (5.3).
    pub async fn attach_command(&self, host: &str, slug: &str) -> Result<Spawn> {
        let h = self.host(host)?;
        if h.info.lock().unwrap().kind == "keeper" {
            let cmd = if h.is_local {
                let argv = local_cli_argv();
                let mut c = CommandBuilder::new(&argv[0]);
                c.args(&argv[1..]);
                c.args(["attach", slug]);
                if let Some(home) = dirs::home_dir() {
                    c.cwd(home);
                }
                term_env(&mut c);
                Spawn::Local(c)
            } else {
                let cli = h.keeper_cli.lock().unwrap().clone().ok_or_else(|| anyhow!("{host} has no keeper"))?;
                self.remote_term(host, Some(format!("{cli} attach {slug}"))).await?
            };
            self.state.lock().unwrap().last_viewed.insert(format!("{host}/{slug}"), now_secs());
            self.mark_state_dirty();
            return Ok(cmd);
        }
        let t = self.tmux_of(&h)?;
        let cfg = self.cfg();
        let mouse = cfg.hosts.get(host).and_then(|o| o.mouse).unwrap_or(cfg.mouse);
        if mouse {
            let _ = self.run(&h, &tmux::mouse_script(&t, slug, true)).await;
        }
        let target = format!("={slug}");
        let cmd = if h.is_local {
            let mut c = CommandBuilder::new(&t);
            c.args(["-u", "-T", "RGB,clipboard", "attach-session", "-t", &target]);
            if let Some(home) = dirs::home_dir() {
                c.cwd(home);
            }
            term_env(&mut c);
            Spawn::Local(c)
        } else {
            let remote = format!("{} -u -T RGB,clipboard attach-session -t {}", q(&t), q(&target));
            self.remote_term(host, Some(remote)).await?
        };
        let key = format!("{host}/{slug}");
        self.state.lock().unwrap().last_viewed.insert(key, now_secs());
        self.mark_state_dirty();
        Ok(cmd)
    }

    pub async fn login_command(&self, host: &str) -> Result<Spawn> {
        self.remote_term(host, None).await
    }

    /// Starts an ephemeral session (5.6). Returns (session key, pty id, text to type).
    pub async fn start_ephemeral(
        self: &Arc<Self>,
        host: &str,
        dir: &str,
        name: &str,
        kind: &str,
        cols: u16,
        rows: u16,
        chan: IpcChannel<InvokeResponseBody>,
    ) -> Result<(String, u32, String)> {
        let h = self.host(host)?;
        let id = self.next_eph.fetch_add(1, Ordering::SeqCst);
        let cfg = self.cfg();
        let (cmd, powershell) = if h.is_local {
            let shell = cfg.local_shell.clone().unwrap_or_else(default_windows_shell);
            let ps = shell.to_ascii_lowercase().contains("pwsh") || shell.to_ascii_lowercase().contains("powershell");
            let mut c = CommandBuilder::new(&shell);
            let d = expand_local(dir);
            if !d.is_empty() && std::path::Path::new(&d).is_dir() {
                c.cwd(&d);
            } else if let Some(home) = dirs::home_dir() {
                c.cwd(home);
            }
            c.env("MYTERM_SESSION", id.to_string());
            term_env(&mut c);
            (Spawn::Local(c), ps)
        } else {
            let ps = h.info.lock().unwrap().win_powershell;
            let cmd = match self.via(host).await? {
                Via::Builtin(dest) => Spawn::Builtin { dest, cmd: None },
                Via::System(_) => {
                    let mut c = CommandBuilder::new("ssh");
                    c.arg("-t");
                    c.args(channel::SSH_OPTS);
                    c.arg(host);
                    term_env(&mut c);
                    Spawn::Local(c)
                }
            };
            (cmd, ps)
        };
        let mut input = String::new();
        let d = dir.trim();
        if !h.is_local && !d.is_empty() {
            input += &if powershell {
                format!("Set-Location -LiteralPath '{}'; ", d.replace('\'', "''"))
            } else {
                format!("cd /d \"{}\" && ", d.replace('"', ""))
            };
        }
        if kind == "claude" {
            input += &if powershell {
                format!("claude --rc '{}'", name.replace('\'', "''"))
            } else {
                format!("claude --rc \"{}\"", name.replace('"', ""))
            };
        } else if kind == "cygwin" {
            input += config::CYGWIN;
        }
        if !input.is_empty() {
            input.push('\r');
        }
        let app = self.clone();
        let on_exit = Box::new(move |_code: u32| {
            if let Some(e) = app.ephemerals.lock().unwrap().iter_mut().find(|e| e.id == id) {
                e.ended = true;
                e.state = None;
            }
            remove_eph_state_file(id);
            app.emit_snapshot();
        });
        let pty = self.ptys.spawn(cmd, cols, rows, chan, Some(on_exit)).await?;
        let e = Ephemeral {
            id,
            host: host.to_string(),
            name: name.to_string(),
            dir: dir.to_string(),
            kind: if kind == "claude" { "claude" } else { "shell" }.to_string(),
            created: now_secs(),
            ended: false,
            state: None,
            state_at: 0,
        };
        let key = e.to_session().key;
        self.ephemerals.lock().unwrap().push(e);
        if !dir.trim().is_empty() {
            self.touch_folder(host, dir.trim());
        }
        self.emit_snapshot();
        Ok((key, pty, input))
    }

    pub fn running_ephemerals(&self) -> usize {
        self.ephemerals.lock().unwrap().iter().filter(|e| !e.ended).count()
    }

    /// Connects a host that is not connected yet, or reconnects it.
    pub async fn reconnect(&self, host: &str) -> Result<()> {
        let h = self.host(host)?;
        h.activated.store(true, Ordering::SeqCst);
        if let Some(c) = h.channel.lock().unwrap().take() {
            c.kill();
        }
        if let Some(k) = h.keeper.lock().unwrap().take() {
            k.kill();
        }
        if !h.is_local {
            if let Ok(Via::Builtin(dest)) = self.via(host).await {
                sshlib::forget_connection(&dest);
            }
        }
        h.wake.notify_one();
        Ok(())
    }

    /// Saves a host's built-in client details (address, user, port) and
    /// reconnects it with them.
    pub async fn set_host_details(
        &self,
        host: &str,
        address: Option<String>,
        user: Option<String>,
        port: Option<u16>,
    ) -> Result<()> {
        // The pooled connection is keyed by the old details.
        if let Ok(Via::Builtin(old)) = self.via(host).await {
            sshlib::forget_connection(&old);
        }
        config::write_host_details(host, address.as_deref(), user.as_deref(), port)?;
        {
            let mut c = self.config.write().unwrap();
            let o = c.hosts.entry(host.to_string()).or_default();
            let clean = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
            o.address = clean(address);
            o.user = clean(user);
            o.port = port.filter(|p| *p != 22);
        }
        if self.host(host).is_ok() {
            self.reconnect(host).await?;
        }
        Ok(())
    }

    /// Clears a built-in-client host's stored host key, then reconnects.
    pub async fn forget_host_key(&self, host: &str) -> Result<()> {
        let Via::Builtin(dest) = self.via(host).await? else {
            bail!("{host} uses the system ssh; its host keys are in ~/.ssh/known_hosts");
        };
        sshlib::forget_host_key(&dest)?;
        self.reconnect(host).await
    }

    // ---------- attention hooks (8.3) ----------

    pub async fn hooks_plan(&self, host: &str, install: bool) -> Result<HookPlan> {
        let h = self.host(host)?;
        let kind = h.info.lock().unwrap().kind.clone();
        if h.is_local && local_is_windows() {
            let home = dirs::home_dir().ok_or_else(|| anyhow!("no home directory"))?;
            let settings_path = home.join(".claude").join("settings.json");
            let script_path = home.join(".myterm").join("hook.cmd");
            let before = std::fs::read_to_string(&settings_path).unwrap_or_default();
            let cmd = format!("\"{}\"", script_path.to_string_lossy().replace('\\', "/"));
            let after = hooks::merge_settings(&before, &cmd, install)?;
            let script_before = std::fs::read_to_string(&script_path).unwrap_or_default();
            return Ok(HookPlan {
                host: host.into(),
                install,
                files: vec![
                    FileChange::new(script_path.to_string_lossy(), script_before, if install { hooks::HOOK_CMD.replace("\r\n", "\n") } else { String::new() }),
                    FileChange::new(settings_path.to_string_lossy(), before, after),
                ],
            });
        }
        if kind != "tmux" {
            bail!("attention hooks need a connected tmux host (Windows hosts other than this machine are planned for v1.1)");
        }
        let home = h.info.lock().unwrap().home.clone().unwrap_or_default();
        let t = self.tmux_of(&h)?;
        let out = self
            .run(&h, "if [ -f \"$HOME/.claude/settings.json\" ]; then echo EXISTS; cat \"$HOME/.claude/settings.json\"; else echo MISSING; fi")
            .await?;
        let before = out.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default();
        let script_path = format!("{home}/.myterm/hook.sh");
        let after = hooks::merge_settings(&before, &q(&script_path), install)?;
        let script_before = self
            .run(&h, "cat \"$HOME/.myterm/hook.sh\" 2>/dev/null; true")
            .await
            .unwrap_or_default();
        Ok(HookPlan {
            host: host.into(),
            install,
            files: vec![
                FileChange::new(script_path, script_before, if install { hooks::hook_sh(&t) } else { String::new() }),
                FileChange::new(format!("{home}/.claude/settings.json"), before, after),
            ],
        })
    }

    pub async fn hooks_apply(&self, host: &str, install: bool) -> Result<()> {
        let plan = self.hooks_plan(host, install).await?;
        let h = self.host(host)?;
        let script = &plan.files[0];
        let settings = &plan.files[1];
        if h.is_local && local_is_windows() {
            let sp = std::path::Path::new(&script.path);
            let st = std::path::Path::new(&settings.path);
            if install {
                std::fs::create_dir_all(sp.parent().unwrap())?;
                std::fs::write(sp, hooks::HOOK_CMD)?;
            } else {
                let _ = std::fs::remove_file(sp);
            }
            std::fs::create_dir_all(st.parent().unwrap())?;
            if st.exists() {
                std::fs::copy(st, st.with_extension("json.myterm-bak"))?;
            }
            std::fs::write(st, &settings.after)?;
        } else {
            let delim = format!("MYTERM_EOF_{}", now_secs());
            let heredoc = |body: &str| {
                let mut b = body.to_string();
                if !b.ends_with('\n') {
                    b.push('\n');
                }
                format!("<<'{delim}'\n{b}{delim}")
            };
            let mut s = String::from("mkdir -p \"$HOME/.myterm\" \"$HOME/.claude\" || exit 1\n");
            if install {
                s += &format!("cat > \"$HOME/.myterm/hook.sh\" {}\n", heredoc(&script.after));
                s += "chmod +x \"$HOME/.myterm/hook.sh\" || exit 1\n";
            } else {
                s += "rm -f \"$HOME/.myterm/hook.sh\"\n";
            }
            s += "S=\"$HOME/.claude/settings.json\"\n";
            s += "[ -f \"$S\" ] && cp \"$S\" \"$S.myterm-bak\"\n";
            s += &format!("cat > \"$S.myterm-tmp\" {}\n", heredoc(&settings.after));
            // cat into the original keeps a symlinked settings.json a symlink.
            s += "cat \"$S.myterm-tmp\" > \"$S\" && rm -f \"$S.myterm-tmp\"";
            self.run(&h, &s).await?;
        }
        self.set_info(&h, |i| i.hooks_installed = install);
        Ok(())
    }
}

#[derive(Serialize)]
pub struct FileChange {
    pub path: String,
    pub before: String,
    pub after: String,
}

impl FileChange {
    fn new(path: impl Into<String>, before: String, after: String) -> Self {
        FileChange { path: path.into(), before, after }
    }
}

#[derive(Serialize)]
pub struct HookPlan {
    pub host: String,
    pub install: bool,
    pub files: Vec<FileChange>,
}

fn term_env(c: &mut CommandBuilder) {
    c.env("TERM", "xterm-256color");
    c.env("COLORTERM", "truecolor");
}

fn expand_local(dir: &str) -> String {
    let d = dir.trim();
    if let Some(rest) = d.strip_prefix('~') {
        if let Some(home) = dirs::home_dir() {
            return format!("{}{}", home.to_string_lossy(), rest.replace('/', std::path::MAIN_SEPARATOR_STR));
        }
    }
    d.to_string()
}

/// Directory completion on this machine (used where there is no host channel).
fn complete_local(prefix: &str) -> Vec<String> {
    let expanded = expand_local(prefix);
    let split = expanded.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
    let (dir, part) = expanded.split_at(split);
    let shown_dir = &prefix[..prefix.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0)];
    let part = part.to_lowercase();
    let Ok(rd) = std::fs::read_dir(if dir.is_empty() { "." } else { dir }) else { return vec![] };
    let mut out: Vec<String> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.to_lowercase().starts_with(&part))
        .map(|n| format!("{shown_dir}{n}\\"))
        .collect();
    out.sort_by_key(|s| s.to_lowercase());
    out.truncate(200);
    out
}

fn default_windows_shell() -> String {
    let in_path = |exe: &str| {
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|d| d.join(exe).is_file()))
            .unwrap_or(false)
    };
    if in_path("pwsh.exe") { "pwsh.exe".into() } else { "powershell.exe".into() }
}

fn keeper_session(host: &str, k: &KSession) -> Session {
    Session {
        key: format!("{host}/{}", k.id),
        host: host.to_string(),
        slug: k.id.clone(),
        display_name: k.name.clone(),
        kind: k.kind.clone(),
        cwd: k.cwd.clone(),
        state: k.state.clone(),
        state_at: k.state_at,
        created: k.created,
        last_attached: k.last_attached,
        attached: k.attached,
        persistent: true,
        ephemeral_id: None,
        ended: false,
        busy: k.busy.clone(),
        windows: vec![],
    }
}

/// How to run myterm-cli on this machine: a per-build copy of the shipped
/// myterm-cli.exe next to the app (so ssh channels from other machines don't
/// lock it against an update), or in debug builds (console programs) the app
/// itself with --cli.
pub fn local_cli_argv() -> Vec<String> {
    let me = std::env::current_exe().unwrap_or_default();
    let cli = me.with_file_name("myterm-cli.exe");
    if cli.is_file() {
        #[cfg(windows)]
        let cli = crate::keeper::cli::cli_copy(&cli);
        vec![cli.to_string_lossy().into_owned()]
    } else {
        vec![me.to_string_lossy().into_owned(), "--cli".into()]
    }
}

/// The words that run `argv` from a Windows host's default shell.
fn shell_words(argv: &[String], powershell: bool) -> String {
    if powershell {
        let quoted: Vec<String> = argv.iter().map(|a| format!("'{}'", a.replace('\'', "''"))).collect();
        format!("& {}", quoted.join(" "))
    } else {
        let quoted: Vec<String> = argv.iter().map(|a| format!("\"{}\"", a.replace('"', ""))).collect();
        quoted.join(" ")
    }
}

/// Starts (if needed) and connects to this machine's keeper. A keeper from
/// another version with no sessions is replaced by this version's.
#[cfg(windows)]
async fn local_keeper() -> Result<KeeperConn> {
    use crate::keeper::{cli, server, PROTO, VERSION};
    let app = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    server::update_info(serde_json::json!({ "cli": local_cli_argv(), "app": app }));
    cli::ensure_keeper().await?;
    let conn = KeeperConn::local().await?;
    if conn.hello.version == VERSION && conn.hello.proto == PROTO {
        return Ok(conn);
    }
    if conn.list().await.is_ok_and(|l| l.is_empty()) {
        let _ = conn.request(serde_json::json!({ "op": "shutdown" }), Duration::from_secs(5)).await;
        drop(conn);
        tokio::time::sleep(Duration::from_millis(500)).await;
        cli::ensure_keeper().await?;
        return KeeperConn::local().await;
    }
    if conn.hello.proto != PROTO {
        bail!("the running keeper (v{}) is incompatible; end its sessions to update it", conn.hello.version);
    }
    Ok(conn)
}

#[cfg(not(windows))]
async fn local_keeper() -> Result<KeeperConn> {
    bail!("no keeper on this platform")
}

/// Finds myterm on a Windows host (keeper.json, written by the app there) and
/// opens a control channel to its keeper. Returns the connection and the
/// shell words that run myterm-cli on that host.
async fn remote_keeper(via: &Via, powershell: bool) -> Result<(KeeperConn, String)> {
    let read = if powershell {
        r#"Get-Content -Raw "$env:LOCALAPPDATA\myterm\keeper.json""#
    } else {
        r#"type "%LOCALAPPDATA%\myterm\keeper.json""#
    };
    let (text, _) = channel::output(via, read, Duration::from_secs(15)).await?;
    let json = text.find('{').map(|i| &text[i..]).unwrap_or("");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap_or_default();
    let argv: Vec<String> = v["cli"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if argv.is_empty() {
        bail!("myterm has not been run there");
    }
    let words = shell_words(&argv, powershell);
    let conn = KeeperConn::remote(via, &format!("{words} channel")).await?;
    if conn.hello.proto != crate::keeper::PROTO {
        conn.kill();
        bail!("its keeper (v{}) is incompatible with this myterm", conn.hello.version);
    }
    Ok((conn, words))
}

fn keeper_status(k: &KeeperConn) -> String {
    if k.hello.interactive {
        "keeper".into()
    } else {
        // Started through WMI over ssh while nobody was logged on at the desktop.
        "keeper, outside the desktop logon: saved logins and network shares unavailable".into()
    }
}

/// Polls a keeper's sessions until the connection drops.
async fn keeper_loop(app: &Arc<App>, h: &Arc<Host>, k: Arc<KeeperConn>) {
    *h.keeper.lock().unwrap() = Some(k.clone());
    let hello = k.hello.clone();
    let status = keeper_status(&k);
    let local_hooks = h.is_local.then(local_hooks_installed);
    app.set_info(h, |i| {
        i.kind = "keeper".into();
        i.connected = true;
        i.connecting = false;
        i.needs_login = false;
        i.os = "Windows".into();
        i.status = status;
        i.home = Some(hello.home.clone());
        i.user = (!hello.user.is_empty()).then(|| hello.user.clone());
        if let Some(installed) = local_hooks {
            i.hooks_installed = installed;
        }
    });
    loop {
        match k.list().await {
            Ok(list) => {
                let s: Vec<Session> = list.iter().map(|x| keeper_session(&h.alias, x)).collect();
                let changed = *h.sessions.lock().unwrap() != s;
                if changed {
                    app.remember_folders(&h.alias, &s);
                    *h.sessions.lock().unwrap() = s;
                    app.emit_snapshot();
                }
            }
            Err(_) => break,
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = h.wake.notified() => {}
        }
        if k.is_dead() || h.removed.load(Ordering::SeqCst) {
            break;
        }
    }
    k.kill();
    *h.keeper.lock().unwrap() = None;
    if !h.removed.load(Ordering::SeqCst) {
        app.set_info(h, |i| {
            i.kind = "unavailable".into();
            i.connected = false;
            i.status = "connection lost".into();
        });
    }
}

fn local_hooks_installed() -> bool {
    dirs::home_dir()
        .and_then(|d| std::fs::read_to_string(d.join(".claude").join("settings.json")).ok())
        .is_some_and(|s| hooks::is_installed(&s))
}

fn eph_state_dir() -> std::path::PathBuf {
    dirs::home_dir().unwrap_or_default().join(".myterm").join("state")
}

fn remove_eph_state_file(id: u64) {
    let _ = std::fs::remove_file(eph_state_dir().join(id.to_string()));
}

/// Reads hook state files for local ephemeral sessions (8.5).
pub fn poll_ephemeral_states(app: &App) {
    let mut changed = false;
    {
        let mut eph = app.ephemerals.lock().unwrap();
        for e in eph.iter_mut().filter(|e| !e.ended && e.host == LOCAL) {
            let path = eph_state_dir().join(e.id.to_string());
            let (state, at) = match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let s = text.trim().to_string();
                    let at = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    (if s.is_empty() { None } else { Some(s) }, at)
                }
                Err(_) => (None, 0),
            };
            if e.state != state || e.state_at != at {
                e.state = state;
                e.state_at = at;
                changed = true;
            }
        }
    }
    if changed {
        app.emit_snapshot();
    }
}

enum ConnectError {
    Windows { powershell: bool },
    NeedsLogin(String),
    /// The built-in client was refused (key not accepted, host key changed).
    NeedsKey(String),
    Failed(String),
}

fn last_line(s: &str) -> String {
    s.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("").to_string()
}

fn needs_login(stderr: &str) -> bool {
    let l = stderr.to_ascii_lowercase();
    [
        "permission denied",
        "host key verification failed",
        "passphrase",
        "remote host identification",
        "authenticity of host",
        "too many authentication failures",
        "keyboard-interactive",
    ]
    .iter()
    .any(|p| l.contains(p))
}

fn connect_error(e: anyhow::Error) -> ConnectError {
    match e.downcast_ref::<sshlib::NeedsKey>() {
        Some(k) => ConnectError::NeedsKey(k.0.clone()),
        None => ConnectError::Failed(e.to_string()),
    }
}

async fn connect(app: &App, h: &Host) -> Result<(Arc<Channel>, tmux::Bootstrap, bool), ConnectError> {
    let via = if h.is_local { None } else { Some(app.via(&h.alias).await.map_err(connect_error)?) };
    app.set_info(h, |i| i.builtin = matches!(via, Some(Via::Builtin(_))));
    // A host last seen as Windows is probed first: its default shell cannot
    // run /bin/sh, and finding that out through the channel takes a timeout.
    let cached_windows = app.state.lock().unwrap().hosts.get(&h.alias).is_some_and(|c| c.kind == "windows");
    if let (true, Some(v)) = (cached_windows, &via) {
        if let Probe::Windows { powershell } = channel::probe(v).await {
            return Err(ConnectError::Windows { powershell });
        }
    }
    let target = match &via {
        None => Target::LocalShell,
        Some(v) => Target::Remote(v.clone()),
    };
    let ch = Channel::spawn(&target).await.map_err(connect_error)?;
    let cfg = app.cfg();
    let override_path = cfg.hosts.get(&h.alias).and_then(|o| o.tmux_path.clone());
    let script = format!(
        "{}\ngrep -qs '.myterm/hook' \"$HOME/.claude/settings.json\" && echo HOOKS=yes\ntrue",
        tmux::bootstrap_script(override_path.as_deref())
    );
    // The first request also covers connecting and authenticating, which can
    // take several seconds over relayed links.
    match ch.run(&script, Duration::from_secs(40)).await {
        Ok(r) => {
            let b = tmux::parse_bootstrap(&r.out);
            if b.os.is_empty() {
                ch.kill();
                return Err(ConnectError::Failed(last_line(&r.out)));
            }
            let hooks = r.out.lines().any(|l| l == "HOOKS=yes");
            Ok((ch, b, hooks))
        }
        Err(e) => {
            // Give stderr a moment to arrive after the process exits.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let err = ch.stderr_text();
            ch.kill();
            let Some(via) = via else {
                return Err(ConnectError::Failed(e.to_string()));
            };
            if matches!(via, Via::System(_)) && needs_login(&err) {
                return Err(ConnectError::NeedsLogin(last_line(&err)));
            }
            match channel::probe(&via).await {
                Probe::Windows { powershell } => Err(ConnectError::Windows { powershell }),
                Probe::Other(msg) => {
                    let msg = if last_line(&err).is_empty() { last_line(&msg) } else { last_line(&err) };
                    Err(ConnectError::Failed(if msg.is_empty() { e.to_string() } else { msg }))
                }
            }
        }
    }
}

async fn host_task(app: Arc<App>, h: Arc<Host>) {
    let mut attempt = 0usize;
    loop {
        if h.removed.load(Ordering::SeqCst) {
            return;
        }
        if !h.activated.load(Ordering::SeqCst) {
            app.set_info(&h, |i| {
                i.connected = false;
                i.connecting = false;
                i.dormant = true;
                i.status = "not connected".into();
            });
            h.wake.notified().await;
            continue;
        }
        app.set_info(&h, |i| i.dormant = false);
        if h.is_local && local_is_windows() {
            app.set_info(&h, |i| {
                i.connecting = true;
                i.status = "starting keeper".into();
            });
            match local_keeper().await {
                Ok(k) => {
                    attempt = 0;
                    keeper_loop(&app, &h, Arc::new(k)).await;
                    if h.removed.load(Ordering::SeqCst) {
                        return;
                    }
                }
                Err(e) => {
                    // As in v1: sessions live in the app's own PTYs.
                    app.set_info(&h, |i| {
                        i.kind = "ephemeral".into();
                        i.connected = true;
                        i.connecting = false;
                        i.os = "Windows".into();
                        i.status = format!("this machine (keeper unavailable: {e})");
                        i.hooks_installed = local_hooks_installed();
                    });
                    h.wake.notified().await;
                    continue;
                }
            }
            backoff(&h, &mut attempt).await;
            continue;
        }
        app.set_info(&h, |i| {
            i.connecting = true;
            i.status = "connecting".into();
        });
        match connect(&app, &h).await {
            Ok((ch, b, hooks_installed)) => {
                let tmux_ok = b.tmux.is_some() && b.version.as_deref().is_some_and(tmux::version_ok);
                let status = match (&b.tmux, &b.version) {
                    (None, _) => "tmux not found".to_string(),
                    (Some(_), Some(v)) if !tmux::version_ok(v) => format!("{v} is older than 3.2"),
                    (Some(t), None) => format!("can't run tmux at {t}"),
                    _ => "connected".to_string(),
                };
                {
                    let mut st = app.state.lock().unwrap();
                    st.hosts.insert(
                        h.alias.clone(),
                        config::HostCache {
                            kind: if tmux_ok { "tmux".into() } else { "unavailable".into() },
                            tmux_path: b.tmux.clone(),
                            os: Some(b.os.clone()),
                        },
                    );
                }
                app.mark_state_dirty();
                app.set_info(&h, |i| {
                    i.kind = if tmux_ok { "tmux".into() } else { "unavailable".into() };
                    i.connected = tmux_ok;
                    i.connecting = false;
                    i.needs_login = false;
                    i.status = status;
                    i.os = b.os.clone();
                    i.tmux = b.tmux.clone();
                    i.tmux_version = b.version.clone();
                    i.home = Some(b.home.clone());
                    i.user = (!b.user.is_empty()).then(|| b.user.clone());
                    i.hooks_installed = hooks_installed;
                });
                if !tmux_ok {
                    ch.kill();
                } else {
                    attempt = 0;
                    *h.channel.lock().unwrap() = Some(ch.clone());
                    let t = b.tmux.clone().unwrap();
                    let script = tmux::list_script(&t);
                    loop {
                        match ch.run(&script, Duration::from_secs(15)).await {
                            Ok(r) => {
                                let status = match tmux::parse_list(&h.alias, r.code, &r.out) {
                                    ListResult::Sessions(s) => {
                                        let changed = *h.sessions.lock().unwrap() != s;
                                        if changed {
                                            app.remember_folders(&h.alias, &s);
                                            *h.sessions.lock().unwrap() = s;
                                            app.emit_snapshot();
                                        }
                                        "connected".to_string()
                                    }
                                    // Shown on the host instead of a silently empty list.
                                    ListResult::Error(e) => format!("tmux: {e}"),
                                };
                                app.set_info(&h, |i| i.status = status);
                            }
                            Err(_) => break,
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            _ = h.wake.notified() => {}
                        }
                        if ch.is_dead() || h.removed.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    ch.kill();
                    *h.channel.lock().unwrap() = None;
                    if h.removed.load(Ordering::SeqCst) {
                        return;
                    }
                    app.set_info(&h, |i| {
                        i.kind = "unavailable".into();
                        i.connected = false;
                        i.status = "connection lost".into();
                    });
                }
            }
            Err(ConnectError::Windows { powershell }) => {
                app.state.lock().unwrap().hosts.insert(
                    h.alias.clone(),
                    config::HostCache { kind: "windows".into(), tmux_path: None, os: Some("Windows".into()) },
                );
                app.mark_state_dirty();
                app.set_info(&h, |i| i.win_powershell = powershell);
                let keeper = async { remote_keeper(&app.via(&h.alias).await?, powershell).await };
                let why = match keeper.await {
                    Ok((k, words)) => {
                        attempt = 0;
                        *h.keeper_cli.lock().unwrap() = Some(words);
                        keeper_loop(&app, &h, Arc::new(k)).await;
                        if h.removed.load(Ordering::SeqCst) {
                            return;
                        }
                        backoff(&h, &mut attempt).await;
                        continue;
                    }
                    Err(e) => e.to_string(),
                };
                app.set_info(&h, |i| {
                    i.kind = "ephemeral".into();
                    i.connected = true;
                    i.connecting = false;
                    i.needs_login = false;
                    i.os = "Windows".into();
                    let shell = if powershell { "PowerShell" } else { "cmd" };
                    i.status = format!("Windows ({shell}); no keeper: {why}");
                });
                attempt = 0;
                // Nothing to poll; wait for an explicit reconnect.
                h.wake.notified().await;
                continue;
            }
            Err(ConnectError::NeedsLogin(msg)) => {
                app.set_info(&h, |i| {
                    i.kind = "unavailable".into();
                    i.connected = false;
                    i.connecting = false;
                    i.needs_login = true;
                    i.status = if msg.is_empty() { "needs interactive login".into() } else { format!("needs interactive login: {msg}") };
                });
            }
            Err(ConnectError::NeedsKey(msg)) => {
                app.set_info(&h, |i| {
                    i.kind = "unavailable".into();
                    i.connected = false;
                    i.connecting = false;
                    i.needs_login = false;
                    i.status = format!("needs key: {msg}");
                });
            }
            Err(ConnectError::Failed(msg)) => {
                app.set_info(&h, |i| {
                    i.kind = "unavailable".into();
                    i.connected = false;
                    i.connecting = false;
                    i.needs_login = false;
                    i.status = if msg.is_empty() { "unreachable".into() } else { msg };
                });
            }
        }
        backoff(&h, &mut attempt).await;
    }
}

/// Waits before the next connection attempt; a wake (click) cuts it short.
async fn backoff(h: &Host, attempt: &mut usize) {
    let wait = BACKOFF[(*attempt).min(BACKOFF.len() - 1)];
    *attempt += 1;
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
        _ = h.wake.notified() => { *attempt = 0; }
    }
}
