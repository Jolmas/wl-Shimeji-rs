//! Standalone Rust port of the KWin support plugin.
//!
//! The original C plugin is a `*.so` loaded by `wl_shimeji`; this binary is a
//! D-Bus daemon that exposes the *exact same* service, object path, interface
//! and method signatures so that the JavaScript scripts injected into KWin
//! keep working unchanged (see `scripts/`).
//!
//! KWin -> plugin events are D-Bus **method calls**, not signals
//! (`data.js` uses `callDBus(..., callback)`), therefore the four calls below
//! are implemented as methods of `KWinSupportIface`.  The plugin -> KWin
//! direction uses the `#[zbus::proxy]` definitions in this file.

use anyhow::{Context, Result};
use log::{debug, info, warn};
use nix::sys::memfd::{memfd_create, MFdFlags};
use std::{
    collections::HashMap,
    fs::File,
    io::{Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use zbus::{
    fdo::{RequestNameFlags, RequestNameReply},
    Connection,
};

/// `root.c:260`, `data.js:2`.
const WELL_KNOWN_NAME: &str = "com.github.CluelessCatBurger.WlShimeji.KWinSupport";
/// `root.c:266`, `data.js:2`.
const OBJECT_PATH: &str = "/";

/// `root.c:16`, `root.c:277`.
const KWIN_PLUGIN_NAME: &str = "WlShimeji.KWinSupport";

// ---------------------------------------------------------------------------
// Proxies for KWin's D-Bus API (`root.c:96-106`, `root.c:147-157`,
// `root.c:178-187`, `root.c:213-222`).
// ---------------------------------------------------------------------------

#[zbus::proxy(
    interface = "org.kde.kwin.Scripting",
    default_service = "org.kde.KWin",
    default_path = "/Scripting"
)]
trait KWinScripting {
    /// `loadScript(s) -> i`; the string is a `/proc/<pid>/fd/<n>` path.
    #[zbus(name = "loadScript")]
    fn load_script(&self, path: &str) -> zbus::Result<i32>;

    /// `unloadScript(s)`; the string is the script name, not a path.
    #[zbus(name = "unloadScript")]
    fn unload_script(&self, name: &str) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.kde.kwin.Script", default_service = "org.kde.KWin")]
trait KWinScript {
    /// `run()` on `/Scripting/Script<id>`.
    #[zbus(name = "run")]
    fn run(&self) -> zbus::Result<()>;

    /// `stop()` on `/Scripting/Script<id>`.
    #[zbus(name = "stop")]
    fn stop(&self) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------
// State shared between the exported D-Bus interface and the script manager.
// ---------------------------------------------------------------------------

/// Globals `window_internal_id`, `new_x`, `new_y` from `root.c:43-48`, plus
/// the last cursor/active-window values received from KWin.
#[derive(Default)]
struct Shared {
    window_internal_id: String,
    new_x: i32,
    new_y: i32,
    cursor: (i32, i32),
    active_window: Option<(bool, i32, i32, i32, i32)>,
}

impl Shared {
    fn guard(shared: &Arc<Mutex<Self>>) -> MutexGuard<'_, Self> {
        // Never panic because of a poisoned mutex: the daemon must keep
        // answering KWin's method calls.
        shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Service side: the four D-Bus methods from `root.c:55-70`.
struct KWinSupportIface {
    shared: Arc<Mutex<Shared>>,
}

// `spawn = false` keeps delivery ordered (`window_moved_hint()` followed by
// `new_ie_position()` must see the INT32_MIN sentinel), as recommended by the
// zbus documentation. None of these methods calls D-Bus, so no deadlock.
#[zbus::interface(
    name = "com.github.CluelessCatBurger.WlShimeji.KWinSupport.iface",
    spawn = false
)]
impl KWinSupportIface {
    /// `cursor(ii) -> ""`, `root.c:304-316`.
    #[zbus(name = "cursor")]
    fn cursor(&self, x: i32, y: i32) {
        debug!("[KWinSupport] cursor({x}, {y})");
        Shared::guard(&self.shared).cursor = (x, y);
        // The C plugin calls set_cursor_cb(x, y) here. A standalone daemon has
        // no host callbacks; the value is kept in shared state for consumers.
    }

    /// `active_ie(sbiiii) -> ""`, `root.c:349-369`.
    #[zbus(name = "active_ie")]
    fn active_ie(&self, id: &str, is_active: bool, x: i32, y: i32, width: i32, height: i32) {
        debug!("[KWinSupport] active_ie({id:?}, {is_active}, {x}, {y}, {width}, {height})");
        let mut state = Shared::guard(&self.shared);
        state.window_internal_id.clear();
        state.window_internal_id.push_str(id); // "" means: no active window
        state.active_window = Some((is_active, x, y, width, height));
    }

    /// `new_ie_position() -> sii`, `root.c:435-442`.
    #[zbus(name = "new_ie_position")]
    #[zbus(out_args("id", "x", "y"))]
    fn new_ie_position(&self) -> (String, i32, i32) {
        let state = Shared::guard(&self.shared);
        (state.window_internal_id.clone(), state.new_x, state.new_y)
    }

    /// `window_moved_hint() -> ""`, `root.c:444-455`.
    #[zbus(name = "window_moved_hint")]
    fn window_moved_hint(&self) {
        debug!("[KWinSupport] window_moved_hint()");
        let mut state = Shared::guard(&self.shared);
        // move.js treats INT32_MIN/INT32_MIN as "do not move the window".
        state.new_x = i32::MIN;
        state.new_y = i32::MIN;
    }
}

// ---------------------------------------------------------------------------
// KWin script lifecycle (`root.c:76-228`, `root.c:371-433`).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum ScriptKind {
    Data,
    Move,
    Activate,
    Restore,
}

impl ScriptKind {
    const ALL: [Self; 4] = [Self::Data, Self::Move, Self::Activate, Self::Restore];

    fn name(self) -> &'static str {
        match self {
            Self::Data => "WlShimeji.KWinSupport",
            Self::Move => "WlShimeji.KWinSupport.move",
            Self::Activate => "WlShimeji.KWinSupport.activate",
            Self::Restore => "WlShimeji.KWinSupport.restore",
        }
    }

    fn source(self) -> &'static str {
        match self {
            // Identical to the binaries embedded in the C plugin with
            // `ld -r -b binary` (Makefile:8-38).
            Self::Data => include_str!("../scripts/data.js"),
            Self::Move => include_str!("../scripts/move.js"),
            Self::Activate => include_str!("../scripts/activate.js"),
            Self::Restore => include_str!("../scripts/restore.js"),
        }
    }
}

#[derive(Default)]
struct ScriptState {
    ids: HashMap<ScriptKind, i32>,
    /// memfd files must stay open while KWin may read `/proc/<pid>/fd/<n>`.
    files: HashMap<ScriptKind, File>,
}

#[derive(Clone)]
struct ScriptManager {
    conn: Connection,
    state: Arc<tokio::sync::Mutex<ScriptState>>,
}

impl ScriptManager {
    fn new(conn: Connection) -> Self {
        Self {
            conn,
            state: Arc::new(tokio::sync::Mutex::new(ScriptState::default())),
        }
    }

    async fn scripting(&self) -> zbus::Result<KWinScriptingProxy<'_>> {
        // Both defaults are known, so the generated constructor needs no
        // destination/path arguments.
        KWinScriptingProxy::new(&self.conn).await
    }

    /// `unregister_kwin_plugin` (`root.c:143-168`): unload by script name.
    async fn unload_named(&self, kind: ScriptKind) -> Result<()> {
        self.scripting()
            .await?
            .unload_script(kind.name())
            .await
            .with_context(|| format!("unloadScript({}) failed", kind.name()))
    }

    /// `unload_kwin_plugin` (`root.c:170-198`): stop `/Scripting/Script<id>`.
    async fn stop(&self, kind: ScriptKind) -> Result<()> {
        let id = {
            let mut state = self.state.lock().await;
            state.ids.remove(&kind)
        };
        let Some(id) = id else { return Ok(()) };

        let path = format!("/Scripting/Script{id}");
        let proxy = KWinScriptProxy::new(&self.conn, path.as_str()).await?;
        if let Err(err) = proxy.stop().await {
            warn!("[KWinSupport] stop({id}) failed: {err}");
        }
        drop(self.state.lock().await.files.remove(&kind));
        Ok(())
    }

    /// `register_kwin_plugin` (`root.c:76-141`): write the JS to a memfd and
    /// pass its `/proc/<pid>/fd/<n>` path to KWin (an `s`, not a D-Bus `h`).
    async fn load(&self, kind: ScriptKind) -> Result<i32> {
        let fd = memfd_create(kind.name(), MFdFlags::empty())
            .context("memfd_create failed (KWin scripts need a readable /proc fd)")?;
        let mut file = File::from(fd);
        file.write_all(kind.source().as_bytes())?;
        file.seek(SeekFrom::Start(0))?;

        let proc_path = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
        let id = self
            .scripting()
            .await?
            .load_script(&proc_path)
            .await
            .with_context(|| format!("loadScript({proc_path}) failed; is org.kde.KWin running?"))?;

        // Keep the memfd alive for the lifetime of the loaded script, exactly
        // like the `fd_map` in the C implementation.
        self.state.lock().await.files.insert(kind, file);
        Ok(id)
    }

    /// `start_kwin_script` (`root.c:200-228`).
    async fn run(&self, id: i32) -> Result<()> {
        if id < 0 {
            return Err(anyhow::anyhow!("invalid KWin script id {id}"));
        }
        let path = format!("/Scripting/Script{id}");
        KWinScriptProxy::new(&self.conn, path.as_str())
            .await?
            .run()
            .await
            .with_context(|| format!("run() failed for script {id}"))?;
        Ok(())
    }

    /// Stop the previous instance, load a fresh script and run it: the exact
    /// sequence used by `wl_shimeji_plugin_move/activate/restore`.
    async fn replace_and_run(&self, kind: ScriptKind) -> Result<()> {
        if let Err(err) = self.stop(kind).await {
            warn!(
                "[KWinSupport] could not stop previous {} script: {err:#}",
                kind.name()
            );
        }
        let id = self.load(kind).await?;
        self.state.lock().await.ids.insert(kind, id);
        match self.run(id).await {
            Ok(()) => {
                debug!("[KWinSupport] started {} as script {id}", kind.name());
                Ok(())
            }
            Err(err) => {
                self.state.lock().await.ids.remove(&kind);
                Err(err)
            }
        }
    }

    /// On startup drop scripts left behind by a previous instance
    /// (`root.c:272-275`). Failures are non-fatal in the original too; unlike
    /// the C version we also clean up `.activate`.
    async fn discard_previous(&self) {
        for kind in ScriptKind::ALL {
            if let Err(err) = self.unload_named(kind).await {
                debug!(
                    "[KWinSupport] no previous {} script to unload: {err}",
                    kind.name()
                );
            }
        }
    }

    /// `wl_shimeji_plugin_deinit` (`root.c:318-347`), including the two
    /// missing cleanup steps of the C original (`.activate` and `activate_id`).
    async fn shutdown(&self) {
        for kind in ScriptKind::ALL {
            if let Err(err) = self.unload_named(kind).await {
                warn!(
                    "[KWinSupport] unloadScript({}) failed: {err:#}",
                    kind.name()
                );
            }
            if let Err(err) = self.stop(kind).await {
                warn!("[KWinSupport] stop({}) failed: {err:#}", kind.name());
            }
        }
    }
}

/// Additive control API: triggers the C plugin's move/activate/restore
/// operations over D-Bus. It lives on the same object path as the original.
struct ControlIface {
    shared: Arc<Mutex<Shared>>,
    scripts: ScriptManager,
}

#[zbus::interface(name = "com.github.CluelessCatBurger.WlShimeji.KWinSupport.Control")]
impl ControlIface {
    /// Equivalent to `wl_shimeji_plugin_move(self, x, y)`: remember the target
    /// position (`new_ie_position()` answers it) and load/run `move.js`.
    #[zbus(name = "move")]
    async fn move_ie(&self, x: i32, y: i32) -> zbus::fdo::Result<()> {
        {
            let mut state = Shared::guard(&self.shared);
            state.new_x = x;
            state.new_y = y;
        }
        self.scripts
            .replace_and_run(ScriptKind::Move)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("{err:#}")))
    }

    /// Equivalent to `wl_shimeji_plugin_activate(self)`.
    #[zbus(name = "activate")]
    async fn activate_ie(&self) -> zbus::fdo::Result<()> {
        self.scripts
            .replace_and_run(ScriptKind::Activate)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("{err:#}")))
    }

    /// Equivalent to `wl_shimeji_plugin_restore(self)`: relocate off-screen
    /// windows through KWin (`restore.js`).
    #[zbus(name = "restore")]
    async fn restore_windows(&self) -> zbus::fdo::Result<()> {
        self.scripts
            .replace_and_run(ScriptKind::Restore)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("{err:#}")))
    }
}

// ---------------------------------------------------------------------------
// Main loop.
// ---------------------------------------------------------------------------

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    match std::env::var("XDG_CURRENT_DESKTOP").as_deref() {
        Ok("KDE") => {}
        Ok(other) => {
            warn!("[KWinSupport] XDG_CURRENT_DESKTOP={other:?} (expected KDE), continuing")
        }
        Err(_) => warn!("[KWinSupport] XDG_CURRENT_DESKTOP is unset (KWin plugin expects KDE)"),
    }

    let shared = Arc::new(Mutex::new(Shared::default()));
    let conn = Connection::session()
        .await
        .context("failed to connect to the session bus (DBUS_SESSION_BUS_ADDRESS?)")?;

    // Register the interfaces *before* claiming the well-known name so that
    // calls arriving immediately after acquisition are not lost.
    conn.object_server()
        .at(
            OBJECT_PATH,
            KWinSupportIface {
                shared: Arc::clone(&shared),
            },
        )
        .await?;

    let scripts = ScriptManager::new(conn.clone());
    conn.object_server()
        .at(
            OBJECT_PATH,
            ControlIface {
                shared: Arc::clone(&shared),
                scripts: scripts.clone(),
            },
        )
        .await?;

    // sd_bus_request_name(..., 0) queued; DoNotQueue avoids two daemons
    // injecting duplicate KWin scripts. This is the behaviour recommended in
    // rust/research/kwinsupport-zbus.md §5.3.
    match conn
        .request_name_with_flags(WELL_KNOWN_NAME, RequestNameFlags::DoNotQueue.into())
        .await?
    {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            info!("[KWinSupport] acquired {WELL_KNOWN_NAME} on {OBJECT_PATH}");
        }
        reply => {
            warn!("[KWinSupport] name {WELL_KNOWN_NAME} is already taken ({reply:?}); exiting");
            return Ok(());
        }
    }

    // KWin may start after us (or not at all). Keep serving the D-Bus API and
    // retry script registration with exponential backoff.
    async fn try_initialize(scripts: &ScriptManager) -> bool {
        scripts.discard_previous().await;
        match scripts.replace_and_run(ScriptKind::Data).await {
            Ok(()) => {
                info!("[KWinSupport] KWin scripts initialized ({KWIN_PLUGIN_NAME})");
                true
            }
            Err(err) => {
                warn!("[KWinSupport] KWin is unavailable, retrying later: {err:#}");
                false
            }
        }
    }

    let mut ready = try_initialize(&scripts).await;
    let mut backoff = Duration::from_secs(2);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(backoff), if !ready => {
                ready = try_initialize(&scripts).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }

    if ready {
        info!("[KWinSupport] service ready; waiting for shutdown");
    }
    scripts.shutdown().await;
    info!("[KWinSupport] successfully deinitialized");

    Ok(())
}
