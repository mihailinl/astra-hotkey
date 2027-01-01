//! Linux **Wayland** global-hotkey backend — the `org.freedesktop.portal.GlobalShortcuts`
//! XDG portal via [`ashpd`].
//!
//! On Wayland an app **cannot** silently grab global keys (the compositor owns
//! input, by design — anti-keylogger). The blessed path is the GlobalShortcuts
//! portal: we register `{id, description, preferred_trigger}`, the **compositor**
//! decides/binds the actual key (and may show its own dialog), and it streams
//! activations back to us *by id*. We never learn a raw keysym and never grab.
//!
//! ## Why an actor on its own runtime
//! The portal is async D-Bus and the proxy/session/signal-streams are neither
//! `Send` nor cheap to recreate, so they live on **one** dedicated thread running
//! a current-thread tokio runtime — the "portal actor". The C ABI (called from
//! the daemon's threads) talks to it over a channel:
//!
//! - `set_shortcuts` / `configure` are **fire-and-forget** commands. This is
//!   deliberate: KDE's `BindShortcuts` can pop a modal dialog and not return
//!   until the user dismisses it. Blocking the daemon thread for user-interaction
//!   time would be a bug, so we send the command and return immediately. The
//!   *result* arrives later via the `on_bindings_changed` callback → the daemon
//!   re-reads `hotkey_get_bindings`. That asynchronous-truth path is exactly what
//!   makes "I rebound it in System Settings but Astra shows the old key"
//!   structurally impossible.
//! - Activations arrive on the portal's `Activated` / `Deactivated` signals and
//!   are funneled straight to `on_activated(id, pressed)`.
//! - `ShortcutsChanged` (user rebound a key) refreshes the cache and fires
//!   `on_bindings_changed`.
//!
//! ## One link per name
//! The portal files everything that arrives on one bus connection under ONE
//! application id, chosen once per connection. So a name is a [`Link`]: its own
//! connection, session and signal streams. There is one under the host's own id,
//! and on a manual-bind compositor (Hyprland) a second one under the id the
//! application was known by before ([`identity::former`]), because there a person
//! wrote that id into their own config. The second link only listens: it never
//! decides what is reported as bound, and a key both names are bound to counts once
//! ([`Held`]).
//!
//! ## Session lifecycle
//! The GlobalShortcuts portal binds a set of shortcuts **once per session**;
//! several compositors ignore a second `BindShortcuts` on the same session. So to
//! reliably *change* the set (or to re-present the compositor's config UI via
//! `configure`) we **recreate the session** and bind again. Bindings persist by
//! app-id across sessions, so the compositor re-applies the user's saved keys
//! silently — recreating is safe and does not re-prompt for unchanged shortcuts.
//! We only rebind when the desired set actually changed, so routine no-op syncs
//! never churn a session or pop a dialog.
//!
//! Selection between this and the X11 backend happens in `linux.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;

use std::collections::HashMap;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Instant;

use ashpd::desktop::global_shortcuts::{
    Activated, BindShortcutsOptions, Deactivated, GlobalShortcuts, NewShortcut, Shortcut,
    ShortcutsChanged,
};
use ashpd::desktop::{CreateSessionOptions, Session};
use ashpd::{zbus, AppID};
use futures_util::{Stream, StreamExt};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::backend::{self, BindingStatus, PortalModel, Provider, ShortcutBinding, ShortcutSpec};
use crate::{hyprland, identity};

/// Commands the C ABI thread sends to the portal actor.
enum Command {
    /// Replace the whole shortcut set (fire-and-forget; result via callback).
    Set(Vec<ShortcutSpec>),
    /// Re-present the compositor's bind UI (fire-and-forget).
    Configure(String),
    /// Tear the actor down (drops the session, ending the portal subscription).
    Shutdown,
}

/// The live command channel. `Mutex<Option<_>>` (not a `OnceCell`) so it can be
/// cleared on shutdown / actor death and re-created on a later `start()` — a
/// `OnceCell` would latch a dead sender forever.
static CMD_TX: Lazy<Mutex<Option<mpsc::UnboundedSender<Command>>>> = Lazy::new(|| Mutex::new(None));
/// `true` between a successful `start()` and the actor's exit.
static ACTOR_ALIVE: AtomicBool = AtomicBool::new(false);

/// Bound on `CreateSession` at startup — it does not show a dialog, so a short
/// wait is safe; if the portal is missing/slow we fall back to Unsupported.
const READY_TIMEOUT: Duration = Duration::from_secs(5);
/// Safety bound on a single `BindShortcuts` await so an abandoned compositor
/// dialog cannot park the actor forever.
const BIND_TIMEOUT: Duration = Duration::from_secs(180);
/// The same bound for the former name. Its compositor binds without a dialog, so there
/// is nobody to wait for, and the actor hears no key while it waits.
const FORMER_BIND_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a refused registration is asked again. The portal takes an id only once
/// it has SEEN the id's `.desktop` entry, and the host may have written that entry a
/// moment ago (a first start, or the first start under a new name): the portal
/// learns of it from a file watch. Giving up at once would file the shortcuts under
/// whatever the portal guesses, and ask the person about them again.
const REGISTER_FOR: Duration = Duration::from_secs(2);
const REGISTER_EVERY: Duration = Duration::from_millis(100);

/// Two presses of one shortcut under two names, this close together, are ONE press
/// of a key bound to both. See [`Held`].
const SAME_PRESS: Duration = Duration::from_millis(300);

/// Start the portal actor. Blocks (up to [`READY_TIMEOUT`]) until the actor has
/// created its session, so the caller learns whether the portal is usable.
///
/// Returns `true` if the GlobalShortcuts portal is available (provider = Portal);
/// `false` otherwise (caller falls back to Unsupported).
pub fn start() -> bool {
    if ACTOR_ALIVE.load(Ordering::SeqCst) {
        return true; // already running
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Command>();
    let (ready_tx, ready_rx) = std_mpsc::channel::<bool>();

    thread::Builder::new()
        .name("astra-hotkey-portal".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    backend::log_error(format!("portal: tokio runtime build failed: {e}"));
                    let _ = ready_tx.send(false);
                    return;
                }
            };
            rt.block_on(actor_main(cmd_rx, ready_tx));
        })
        .ok();

    let ok = ready_rx.recv_timeout(READY_TIMEOUT).unwrap_or(false);
    if ok {
        *CMD_TX.lock() = Some(cmd_tx);
        ACTOR_ALIVE.store(true, Ordering::SeqCst);
    }
    ok
}

/// Send the full desired set to the actor. Returns immediately; the real
/// bindings arrive asynchronously via `on_bindings_changed`.
pub fn set_shortcuts(specs: Vec<ShortcutSpec>) -> bool {
    send(Command::Set(specs))
}

/// Ask the compositor to (re-)present its bind UI for the shortcut set.
pub fn configure(id: &str) -> bool {
    send(Command::Configure(id.to_string()))
}

/// Stop the actor and drop the portal session. Clears the channel so a later
/// `start()` can re-bootstrap.
pub fn stop() {
    if let Some(tx) = CMD_TX.lock().take() {
        let _ = tx.send(Command::Shutdown);
    }
    ACTOR_ALIVE.store(false, Ordering::SeqCst);
}

/// Send a command, clearing dead state if the actor's receiver is gone.
fn send(cmd: Command) -> bool {
    let tx = CMD_TX.lock().clone();
    match tx {
        Some(tx) if tx.send(cmd).is_ok() => true,
        _ => {
            // Receiver dropped (actor died) or never started — mark dead so a
            // future `start()` re-bootstraps rather than no-ops forever.
            mark_dead();
            false
        }
    }
}

/// Clear the live channel + alive flag (actor is gone).
fn mark_dead() {
    *CMD_TX.lock() = None;
    ACTOR_ALIVE.store(false, Ordering::SeqCst);
}

/// One name on the portal: its connection's proxy, the session and the signals.
struct Link {
    /// The id it asked the portal for (what the log calls it).
    app_id: String,
    shortcuts: GlobalShortcuts,
    session: Session<GlobalShortcuts>,
    activated: Signal<Activated>,
    /// `Deactivated` (push-to-talk release) and `ShortcutsChanged` (live rebind)
    /// are best-effort: `None` when the portal has none, or once they end.
    deactivated: Option<Signal<Deactivated>>,
    changed: Option<Signal<ShortcutsChanged>>,
}

type Signal<T> = Pin<Box<dyn Stream<Item = T>>>;

/// What a link heard from the portal.
enum Heard {
    Pressed(String),
    Released(String),
    /// The person rebound a key.
    Changed(ShortcutsChanged),
    /// The bus dropped: the link is dead.
    Gone,
}

/// Whether the portal took the id a link asked for.
#[derive(PartialEq, Eq)]
enum Registered {
    Yes,
    No,
}

impl Link {
    /// Connect, register `app_id` and create the session. The registration is the
    /// connection's FIRST portal call, because the portal settles a connection's id
    /// on the first one it answers.
    async fn open(app_id: &str) -> Result<(Self, Registered), String> {
        let connection = zbus::Connection::session()
            .await
            .map_err(|e| format!("no session bus: {e}"))?;
        let registered = register(&connection, app_id).await;
        let shortcuts = GlobalShortcuts::with_connection(connection)
            .await
            .map_err(|e| format!("GlobalShortcuts proxy failed: {e}"))?;
        let session = shortcuts
            .create_session(CreateSessionOptions::default())
            .await
            .map_err(|e| format!("CreateSession failed (portal unavailable?): {e}"))?;
        // `Activated` is essential; without it the portal is unusable.
        let activated: Signal<Activated> = Box::pin(
            shortcuts
                .receive_activated()
                .await
                .map_err(|e| format!("receive_activated failed: {e}"))?,
        );
        let deactivated = match shortcuts.receive_deactivated().await {
            Ok(s) => Some(Box::pin(s) as Signal<Deactivated>),
            Err(e) => {
                backend::log_warn(format!("portal: receive_deactivated unavailable: {e}"));
                None
            }
        };
        let changed = match shortcuts.receive_shortcuts_changed().await {
            Ok(s) => Some(Box::pin(s) as Signal<ShortcutsChanged>),
            Err(e) => {
                backend::log_warn(format!(
                    "portal: receive_shortcuts_changed unavailable: {e}"
                ));
                None
            }
        };
        let link = Self {
            app_id: app_id.to_string(),
            shortcuts,
            session,
            activated,
            deactivated,
            changed,
        };
        Ok((link, registered))
    }

    /// The next signal. An optional stream that ends is dropped, so the loop never
    /// polls a dead one (which would busy-spin).
    async fn next(&mut self) -> Heard {
        loop {
            tokio::select! {
                act = self.activated.next() => return match act {
                    Some(a) => Heard::Pressed(a.shortcut_id().to_string()),
                    None => Heard::Gone,
                },
                deact = next_opt(&mut self.deactivated) => match deact {
                    Some(d) => return Heard::Released(d.shortcut_id().to_string()),
                    None => self.deactivated = None,
                },
                changed = next_opt(&mut self.changed) => match changed {
                    Some(c) => return Heard::Changed(c),
                    None => self.changed = None,
                },
            }
        }
    }

    /// Close the session and create a fresh one in its place: the portal binds a
    /// set once per session.
    async fn renew_session(&mut self) -> Result<(), ashpd::Error> {
        // Closing the old one first unbinds its shortcuts, so the new bind is
        // authoritative.
        let _ = self.session.close().await;
        self.session = self
            .shortcuts
            .create_session(CreateSessionOptions::default())
            .await?;
        Ok(())
    }
}

/// The portal actor: owns the links for its whole life and never lets them cross a
/// thread boundary.
async fn actor_main(
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    ready_tx: std_mpsc::Sender<bool>,
) {
    let mut own = match Link::open(&identity::app_id()).await {
        Ok((link, _)) => link,
        Err(e) => {
            backend::log_warn(format!("portal: {e}"));
            let _ = ready_tx.send(false);
            return;
        }
    };
    // Session created — the portal is usable.
    backend::log_info("portal: GlobalShortcuts session created — backend ready".to_string());
    let _ = ready_tx.send(true);

    let mut former = former_link().await;

    // The set we last bound. Kept so we can (a) skip no-op rebinds, (b) decide
    // whether a new Set requires a fresh session, and (c) let ShortcutsChanged
    // preserve descriptions / surface declined shortcuts as NeedsBinding.
    let mut current: Vec<ShortcutSpec> = Vec::new();
    let mut held = Held::default();
    // Set when the Activated stream terminates (bus dropped): downgrade on exit.
    let mut bus_dropped = false;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(Command::Set(specs)) => {
                    if specs == current {
                        continue; // no-op sync: never churn a session or pop a dialog
                    }
                    // A non-first change needs a fresh session (portal binds once
                    // per session). The first bind reuses the startup session.
                    let first = current.is_empty();
                    if !first {
                        if let Err(e) = own.renew_session().await {
                            backend::log_error(format!("portal: session recreate failed: {e}"));
                            continue;
                        }
                    }
                    current = specs;
                    backend::log_info(format!(
                        "portal: binding {} shortcut(s) to the compositor",
                        current.len()
                    ));
                    bind_own(&own, &current).await;
                    if let Some(link) = &mut former {
                        if let Err(e) = bind_former(link, first, &current).await {
                            backend::log_warn(format!(
                                "portal: the former name '{}' did not bind: {e}",
                                link.app_id
                            ));
                        }
                    }
                }
                Some(Command::Configure(_id)) => {
                    // No per-shortcut configure verb exists; recreate the session
                    // and re-bind the whole set to re-present the compositor's UI.
                    if let Err(e) = own.renew_session().await {
                        backend::log_error(format!(
                            "portal: session recreate (configure) failed: {e}"
                        ));
                        continue;
                    }
                    backend::log_info(
                        "portal: re-presenting the compositor bind dialog (configure)".to_string(),
                    );
                    bind_own(&own, &current).await;
                }
                Some(Command::Shutdown) | None => break,
            },

            heard = own.next() => match heard {
                Heard::Pressed(id) => held.pressed(Name::Own, &id),
                Heard::Released(id) => held.released(Name::Own, &id),
                Heard::Changed(c) => apply_shortcuts(&current, c.shortcuts()),
                Heard::Gone => {
                    backend::log_warn(
                        "portal: Activated stream ended (D-Bus connection dropped)".to_string(),
                    );
                    bus_dropped = true;
                    break;
                }
            },

            heard = next_heard(&mut former) => match heard {
                Heard::Pressed(id) => held.pressed(Name::Former, &id),
                Heard::Released(id) => held.released(Name::Former, &id),
                Heard::Changed(_) => {}
                Heard::Gone => former = None,
            },
        }
    }

    // Closing the sessions ends the portal subscriptions cleanly.
    let _ = own.session.close().await;
    if let Some(link) = former {
        let _ = link.session.close().await;
    }

    if bus_dropped {
        // The portal is gone: stop reporting phantom-bound shortcuts and let the
        // daemon/UI learn the backend died.
        backend::set_provider(Provider::Unsupported);
        backend::mark_all_unsupported();
        backend::invoke_bindings_changed();
        mark_dead();
    }
}

/// Register `app_id` as the application behind `connection`, so the desktop
/// attributes our shortcuts to ONE application instead of the daemon's executable
/// path (which otherwise fragments debug / release / bundle into separate KDE
/// components that conflict over the same key).
///
/// The portal takes the id iff `<app_id>.desktop` is discoverable AND its `Exec`
/// program resolves; the host writes such an entry before it starts us, and a
/// refusal is asked again for [`REGISTER_FOR`]. Best-effort after that: the desktop
/// falls back to its own guess, and the log says so.
async fn register(connection: &zbus::Connection, app_id: &str) -> Registered {
    let id = match AppID::from_str(app_id) {
        Ok(id) => id,
        Err(e) => {
            backend::log_warn(format!("portal: invalid app id '{app_id}': {e}"));
            return Registered::No;
        }
    };
    let asked = Instant::now();
    loop {
        match ashpd::register_host_app_with_connection(connection.clone(), id.clone()).await {
            Ok(()) => {
                backend::log_info(format!("portal: registered app id '{app_id}'"));
                return Registered::Yes;
            }
            Err(e) if refused_for_now(&e) && asked.elapsed() < REGISTER_FOR => {
                tokio::time::sleep(REGISTER_EVERY).await;
            }
            Err(e) => {
                backend::log_info(format!(
                    "portal: the desktop did not take the app id '{app_id}', so it names the \
                     application itself: {e}"
                ));
                return Registered::No;
            }
        }
    }
}

/// Whether the portal answered the registration with a refusal, which a `.desktop`
/// entry it has not seen yet is. A portal too old to have the Registry at all is not
/// one, and there is nothing to wait for.
fn refused_for_now(e: &ashpd::Error) -> bool {
    matches!(e, ashpd::Error::Portal(ashpd::PortalError::Failed(_)))
        || matches!(e, ashpd::Error::Zbus(zbus::Error::MethodError(name, ..))
            if name.as_str().starts_with("org.freedesktop.portal.Error."))
}

/// The link under the former id, where people bind keys themselves. `None` without a
/// former id, off a manual-bind compositor, and when the portal does not take the
/// id: then the session would be filed under the desktop's guess for this process,
/// which can be the very name the own link has.
async fn former_link() -> Option<Link> {
    if !hyprland::is_hyprland() {
        return None;
    }
    let id = identity::former()?;
    match Link::open(&id).await {
        Ok((link, Registered::Yes)) => {
            backend::log_info(format!("portal: shortcuts answer to '{id}' as well"));
            Some(link)
        }
        Ok((link, Registered::No)) => {
            let _ = link.session.close().await;
            None
        }
        Err(e) => {
            backend::log_warn(format!(
                "portal: no session under the former id '{id}': {e}"
            ));
            None
        }
    }
}

/// Which name an activation came in under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Name {
    Own,
    Former,
}

/// Which shortcuts are down, and under which name. A key bound to both names (a line
/// a person wrote with the old one, and the generated file's with the new one)
/// arrives twice for one press; forwarded twice, a toggle would open and close.
#[derive(Default)]
struct Held {
    /// The shortcuts that are down: the name whose press was forwarded, and when.
    down: HashMap<String, (Name, Instant)>,
    /// When a release was last forwarded: the other name's arrives with it.
    up: HashMap<String, Instant>,
}

impl Held {
    fn pressed(&mut self, name: Name, id: &str) {
        if self.press_counts(name, id, Instant::now()) {
            backend::log_debug(format!("portal: Activated id={id}"));
            backend::invoke_activated(id, true);
        } else {
            backend::log_debug(format!("portal: Activated id={id} again, as {name:?}"));
        }
    }

    fn released(&mut self, name: Name, id: &str) {
        if self.release_counts(name, id, Instant::now()) {
            backend::log_debug(format!("portal: Deactivated id={id}"));
            backend::invoke_activated(id, false);
        } else {
            backend::log_debug(format!("portal: Deactivated id={id} again, as {name:?}"));
        }
    }

    /// Whether a press under `name` is a press of its own. Only the other name's,
    /// and only right after the first, is the same one again: a release that got
    /// lost must not make the other name deaf.
    fn press_counts(&mut self, name: Name, id: &str, now: Instant) -> bool {
        if let Some((by, at)) = self.down.get(id) {
            if *by != name && now.saturating_duration_since(*at) < SAME_PRESS {
                return false;
            }
        }
        self.down.insert(id.to_string(), (name, now));
        true
    }

    /// Whether a release under `name` ends the press. The other name's does not, on
    /// either side of the one that does; a release whose press nobody saw goes through,
    /// because push-to-talk must never be left recording.
    fn release_counts(&mut self, name: Name, id: &str, now: Instant) -> bool {
        let counts = match self.down.get(id) {
            Some((by, _)) => *by == name,
            None => self
                .up
                .get(id)
                .is_none_or(|at| now.saturating_duration_since(*at) >= SAME_PRESS),
        };
        if counts {
            self.down.remove(id);
            self.up.insert(id.to_string(), now);
        }
        counts
    }
}

/// Poll an optional link: if absent, never resolves (so `select!` ignores it).
async fn next_heard(link: &mut Option<Link>) -> Heard {
    match link {
        Some(link) => link.next().await,
        None => std::future::pending().await,
    }
}

/// The same for one optional stream.
async fn next_opt<T>(s: &mut Option<Signal<T>>) -> Option<T> {
    match s {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// Bind the set under the former name, within [`FORMER_BIND_TIMEOUT`]. Nothing is
/// reported from the answer: what is bound is the own link's to say.
async fn bind_former(link: &mut Link, first: bool, desired: &[ShortcutSpec]) -> Result<(), String> {
    tokio::time::timeout(FORMER_BIND_TIMEOUT, bind_former_now(link, first, desired))
        .await
        .unwrap_or_else(|_| Err("no answer from the portal".to_string()))
}

async fn bind_former_now(
    link: &mut Link,
    first: bool,
    desired: &[ShortcutSpec],
) -> Result<(), String> {
    if !first {
        link.renew_session().await.map_err(|e| e.to_string())?;
    }
    link.shortcuts
        .bind_shortcuts(
            &link.session,
            &portal_shortcuts(desired),
            None,
            BindShortcutsOptions::default(),
        )
        .await
        .and_then(|request| request.response().map(|_| ()))
        .map_err(|e| e.to_string())
}

/// Our specs in the portal's form.
fn portal_shortcuts(desired: &[ShortcutSpec]) -> Vec<NewShortcut> {
    desired
        .iter()
        .map(|s| {
            let ns = NewShortcut::new(&s.id, &s.description);
            match &s.preferred {
                Some(p) if !p.trim().is_empty() => {
                    // The compositor reads triggers in the XDG "shortcuts" spec
                    // form (CTRL+LOGO+a), not Astra's "Ctrl+Win+A".
                    let trigger = astra_to_xdg_trigger(p);
                    ns.preferred_trigger(Some(trigger.as_str()))
                }
                _ => ns,
            }
        })
        .collect()
}

/// Bind `desired` under our own name, then refresh the cache from the result and
/// fire the change callback. Bounded by [`BIND_TIMEOUT`] so an abandoned
/// compositor dialog can't park the actor forever.
async fn bind_own(link: &Link, desired: &[ShortcutSpec]) {
    let new_shortcuts = portal_shortcuts(desired);
    // No parent window — the bind dialog is a global affordance, not anchored to
    // one of our windows (the daemon has none on the portal path).
    let fut = link.shortcuts.bind_shortcuts(
        &link.session,
        &new_shortcuts,
        None,
        BindShortcutsOptions::default(),
    );
    match tokio::time::timeout(BIND_TIMEOUT, fut).await {
        Ok(Ok(request)) => match request.response() {
            Ok(resp) => apply_shortcuts(desired, resp.shortcuts()),
            Err(e) => backend::log_warn(format!("portal: BindShortcuts response error: {e}")),
        },
        Ok(Err(e)) => backend::log_warn(format!("portal: BindShortcuts failed: {e}")),
        Err(_) => backend::log_warn(format!(
            "portal: BindShortcuts timed out after {BIND_TIMEOUT:?} (dialog abandoned?)"
        )),
    }
}

/// Merge the compositor's bound shortcuts with our desired specs into the
/// bindings cache, then notify the daemon. A desired spec missing from `bound`
/// is reported as `NeedsBinding` (compositor declined / user hasn't accepted).
fn apply_shortcuts(desired: &[ShortcutSpec], bound: &[Shortcut]) {
    // Manual-bind compositor (Hyprland/wlroots): the compositor returns empty
    // triggers and never binds a key. Delegate to the Hyprland integration, which
    // writes the Astra-owned config, mirrors the desired combo, and surfaces the
    // exact `bind_hint` — ignore the (empty) compositor `bound` list entirely.
    if backend::portal_model() == PortalModel::Manual {
        crate::hyprland::sync_manual(desired);
        return;
    }

    let bindings: Vec<ShortcutBinding> = desired
        .iter()
        .map(|spec| {
            let key = bound.iter().find(|b| b.id() == spec.id).and_then(|b| key_of(b.trigger_description()));
            ShortcutBinding {
                id: spec.id.clone(),
                status: if key.is_some() { BindingStatus::Bound } else { BindingStatus::NeedsBinding },
                combo: key,
                description: spec.description.clone(),
                bind_hint: None,
            }
        })
        .collect();

    // One breadcrumb per shortcut so the daemon log shows exactly which roles the
    // compositor bound vs. silently declined (NeedsBinding) — the data that was
    // previously invisible when an overlay/PTT key "did nothing".
    for b in &bindings {
        match b.status {
            BindingStatus::Bound => backend::log_info(format!(
                "portal: bound {} -> {}",
                b.id,
                b.combo.as_deref().unwrap_or("?")
            )),
            BindingStatus::NeedsBinding => backend::log_warn(format!(
                "portal: {} NOT bound (compositor declined / awaiting user accept)",
                b.id
            )),
            // The dialog path never produces NeedsCompositorBind (that's the
            // manual-bind/Hyprland branch, handled in `hyprland::sync_manual`).
            BindingStatus::NeedsCompositorBind | BindingStatus::Unsupported => {}
        }
    }

    backend::set_bindings(bindings);
    backend::invoke_bindings_changed();
}

/// The key a desktop says a shortcut has. KDE lists one without a key too, with no description
/// (GNOME leaves it out): that shortcut does nothing, so it isn't bound. GNOME describes a key as a
/// sentence in its own language around GTK's spelling, "Press <Control><Alt>space": that is
/// written as everybody else writes it. KDE names a bare `<` just so, and that isn't GTK's spelling.
fn key_of(trigger_description: &str) -> Option<String> {
    let said = trigger_description.trim();
    let gtk = said.split_whitespace().find(|word| word.starts_with('<')).unwrap_or_default();
    let parts: Vec<String> = gtk
        .split(['<', '>'])
        .filter(|part| !part.is_empty())
        .map(|part| match part {
            "Control" | "Primary" => "Ctrl".to_string(),
            _ => {
                let mut chars = part.chars();
                chars.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default() + chars.as_str()
            }
        })
        .collect();
    if parts.is_empty() {
        return (!said.is_empty()).then(|| said.to_string());
    }
    Some(parts.join("+"))
}

/// Convert an Astra combo (`"Ctrl+Alt+A"`, `"Win+E"`) to the XDG "shortcuts"
/// spec trigger form the portal's `preferred_trigger` expects: modifiers
/// upper-cased (`CTRL`/`ALT`/`SHIFT`/`LOGO`) and the key as an XKB keysym name
/// (single letters lower-cased: `a`). Best-effort — if the compositor can't
/// parse it, the shortcut simply comes back `NeedsBinding` and the user binds it
/// manually, so an imperfect mapping degrades gracefully.
fn astra_to_xdg_trigger(combo: &str) -> String {
    combo
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "CTRL".to_string(),
            "alt" => "ALT".to_string(),
            "shift" => "SHIFT".to_string(),
            "win" | "super" | "meta" | "cmd" | "command" | "logo" => "LOGO".to_string(),
            other => crate::keysym::keysym_name(other),
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the portal is asked for: Astra's default keys, then the three they were until 0.2.10,
    /// which many still have. KDE answers "None" to a name it doesn't know, and the person presses
    /// a key that does nothing.
    #[test]
    fn a_combo_is_asked_for_by_the_names_the_portal_knows() {
        for (combo, trigger) in [
            ("Ctrl+Alt+Space", "CTRL+ALT+space"),
            ("Ctrl+Alt+A", "CTRL+ALT+a"),
            ("Shift+`", "SHIFT+grave"),
            ("Ctrl+`", "CTRL+grave"),
            ("Alt+`", "ALT+grave"),
            ("Ctrl+Win+A", "CTRL+LOGO+a"),
            ("Ctrl+Shift+/", "CTRL+SHIFT+slash"),
            ("Alt+F4", "ALT+F4"),
        ] {
            assert_eq!(astra_to_xdg_trigger(combo), trigger, "{combo}");
        }
    }

    #[test]
    fn a_shortcut_has_the_key_the_desktop_names() {
        assert_eq!(key_of(""), None);
        assert_eq!(key_of(" "), None);
        for (said, key) in [
            ("Ctrl+Alt+Space", "Ctrl+Alt+Space"),
            ("Press <Control><Alt>space", "Ctrl+Alt+Space"),
            ("<Super><Shift>a drücken", "Super+Shift+A"),
            ("Press F9", "Press F9"),
            ("<Control>ё", "Ctrl+Ё"),
            ("<", "<"),
            ("Press <", "Press <"),
        ] {
            assert_eq!(key_of(said).as_deref(), Some(key));
        }
    }

    /// One key bound to both names (and twice to the old one): the overlay opens, it
    /// does not open and close, whichever name comes first in either direction.
    #[test]
    fn a_key_bound_to_both_names_is_pressed_once() {
        let id = "astra.overlay";
        for (first, second) in [(Name::Own, Name::Former), (Name::Former, Name::Own)] {
            for echo_released_first in [true, false] {
                let mut held = Held::default();
                let t = Instant::now();
                assert!(held.press_counts(first, id, t));
                assert!(!held.press_counts(second, id, t));
                assert!(!held.press_counts(second, id, t));
                let t = t + Duration::from_millis(80);
                if echo_released_first {
                    assert!(!held.release_counts(second, id, t));
                    assert!(held.release_counts(first, id, t));
                } else {
                    assert!(held.release_counts(first, id, t));
                    assert!(!held.release_counts(second, id, t));
                }
                assert!(!held.release_counts(second, id, t));
                // A quick second tap is a press again, whichever name it comes under.
                let t = t + Duration::from_millis(50);
                assert!(held.press_counts(second, id, t));
                assert!(held.release_counts(second, id, t + Duration::from_millis(50)));
            }
        }
    }

    /// Another shortcut is another key, however close together.
    #[test]
    fn two_shortcuts_pressed_together_both_count() {
        let mut held = Held::default();
        let t = Instant::now();
        assert!(held.press_counts(Name::Own, "astra.overlay", t));
        assert!(held.press_counts(Name::Former, "astra.ptt", t));
    }

    /// A compositor that reloads its config while a key is down never sends the
    /// release. That must not leave the shortcut deaf under the other name.
    #[test]
    fn a_lost_release_does_not_silence_the_other_name() {
        let mut held = Held::default();
        let t = Instant::now();
        assert!(held.press_counts(Name::Own, "astra.ptt", t));
        assert!(held.press_counts(Name::Former, "astra.ptt", t + Duration::from_secs(1)));
        assert!(held.release_counts(Name::Former, "astra.ptt", t + Duration::from_secs(2)));
    }

    /// A release nobody saw the press of still goes through: push-to-talk must never
    /// be left recording.
    #[test]
    fn a_release_without_a_press_is_forwarded() {
        assert!(Held::default().release_counts(Name::Own, "astra.ptt", Instant::now()));
    }
}
