use std::collections::VecDeque;

use jiff::Timestamp;
use leptos::{prelude::*, task::spawn_local_scoped_with_cancellation};
use leptos_router::{
    NavigateOptions,
    components::{A, Route, Router, Routes},
    hooks::{use_location, use_navigate},
    path,
};
use slskr_types::{
    application::State,
    server::ConnectionState,
    telemetry::{CurrentMetrics, SPEED_WINDOW, SpeedHistory, SpeedSample},
    transfers::TransferDirection,
};

use super::{
    browse::Browse,
    chat::Chat,
    dashboard::Dashboard,
    login_form::LoginForm,
    rooms::Rooms,
    search::Searches,
    setup::SetupWizard,
    system::{System, settings::SettingsPage},
    transfers::Transfers,
    users::Users,
};
use crate::{
    config,
    services::{
        api,
        events::{Event, Events, Status, Topic},
        util,
    },
    ui::{Alert, Brand, Icon, Loading, Modal, ModalAction, StatusDot, ThemeToggle, theme},
};

#[derive(Clone, Copy)]
pub struct AppContext {
    pub state: RwSignal<State>,
    /// Live transfer metrics (speeds, active and queued counts).
    pub metrics: RwSignal<CurrentMetrics>,
    /// The speeds of the last [`SPEED_WINDOW`], oldest first. Kept here so that they are
    /// recorded on every page; the daemon's own record fills in what this tab missed.
    pub speeds: RwSignal<VecDeque<SpeedSample>>,
}

/// Puts the daemon's record in place of the live samples of the same time. `now` is this
/// browser's time when the record arrived.
fn backfill(speeds: &mut VecDeque<SpeedSample>, history: SpeedHistory, now: Timestamp) {
    let skew = now - history.now;
    let mut samples = history.samples;
    for sample in &mut samples {
        sample.at += skew;
    }
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return;
    };
    let (first, last) = (first.at, last.at);
    let after = speeds.partition_point(|sample| sample.at <= last);
    let newer = speeds.split_off(after);
    // A restarted daemon knows less than this tab.
    speeds.truncate(speeds.partition_point(|sample| sample.at < first));
    speeds.extend(samples);
    speeds.extend(newer);
    while speeds
        .front()
        .is_some_and(|first| now - first.at > SPEED_WINDOW)
    {
        speeds.pop_front();
    }
}

pub fn use_connected() -> Signal<bool> {
    let state = expect_context::<AppContext>().state;
    Signal::derive(move || state.with(|state| state.server.state.is_connected()))
}

/// Lets pages end or re-check the session (e.g. after the web password changed).
#[derive(Clone, Copy)]
pub struct SessionControl {
    /// Checks the session again: shows the sign-in form when it ended.
    pub recheck: Callback<()>,
}

/// Session storage key of the page to open once first-run setup is complete.
const SETUP_RETURN_KEY: &str = "slskr-setup-return";

#[derive(Clone, PartialEq)]
enum Session {
    Checking,
    Login,
    /// No web password is set: first-run setup comes first.
    SetupRequired,
    Authenticated {
        passthrough: bool,
    },
    Error(String),
}

/// Navigation that replaces the current history entry.
fn replace() -> NavigateOptions {
    NavigateOptions {
        replace: true,
        ..Default::default()
    }
}

/// The signed-in session; `None` on 401.
async fn session_info() -> Result<Option<slskr_types::session::Session>, api::ApiError> {
    match api::get::<slskr_types::session::Session>("/session").await {
        Ok(session) => Ok(Some(session)),
        Err(error) if error.status == 401 => Ok(None),
        Err(error) => Err(error),
    }
}

async fn check_session() -> Result<Session, api::ApiError> {
    let auth = api::get::<slskr_types::session::AuthInfo>("/auth").await?;
    if auth.setup_required {
        return Ok(Session::SetupRequired);
    }
    let passthrough = !auth.enabled;
    Ok(match session_info().await? {
        Some(_) => Session::Authenticated { passthrough },
        None => Session::Login,
    })
}

fn loading() -> impl IntoView {
    view! { <Loading page=true label="Connecting to slskr"/> }
}

/// The centered one-card layout of the sign-in, setup and error screens: the brand and the
/// theme toggle on top, the content below.
#[component]
pub(super) fn AuthLayout(
    /// Wider content (the setup wizard).
    #[prop(optional)]
    wide: bool,
    children: Children,
) -> impl IntoView {
    let class = if wide {
        "auth__card auth__card--wide"
    } else {
        "auth__card"
    };
    view! {
        <div class="auth">
            <header class="container app-header">
                <div class="app-header__bar">
                    <Brand/>
                    <div class="app-header__actions"><ThemeToggle/></div>
                </div>
            </header>
            <main class="container auth__main">
                <div class=class>{children()}</div>
            </main>
        </div>
    }
}

#[component]
fn ConnectionError(message: String, retry: Callback<()>) -> impl IntoView {
    view! {
        <AuthLayout>
            <div class="card">
                <div class="card__header">
                    <div>
                        <h1 class="card__title">"Could not connect to slskr"</h1>
                        <p class="card__description">"The daemon did not answer. Check that it is running, then retry."</p>
                    </div>
                </div>
                <div class="card__content stack">
                    <Alert variant="danger">{message}</Alert>
                    <button type="button" class="btn btn--primary btn--block" on:click=move |_| retry.run(())>
                        <Icon name="refresh-cw"/>"Retry"
                    </button>
                </div>
            </div>
        </AuthLayout>
    }
}

/// First-run setup: shows the wizard at `/setup`, remembering the page that was opened so
/// it opens once setup is complete.
#[component]
fn SetupGate(on_done: Callback<()>) -> impl IntoView {
    let navigate = use_navigate();
    let location = use_location();
    let base = config::url_base();
    let path = location.pathname.get_untracked();
    let relative = path
        .strip_prefix(base.as_str())
        .unwrap_or(&path)
        .trim_end_matches('/')
        .to_owned();
    if relative != "/setup" {
        if !relative.is_empty() {
            let mut target = relative.clone();
            let search = location.search.get_untracked();
            if !search.is_empty() {
                target.push('?');
                target.push_str(&search);
            }
            util::set_session_item(SETUP_RETURN_KEY, &target);
        }
        navigate("/setup", replace());
    }
    let done = Callback::new(move |()| {
        let target = util::session_storage()
            .and_then(|storage| {
                let target = storage.get_item(SETUP_RETURN_KEY).ok().flatten();
                let _ = storage.remove_item(SETUP_RETURN_KEY);
                target
            })
            .filter(|target| target.starts_with('/') && !target.starts_with("/setup"))
            .unwrap_or_else(|| "/overview".to_owned());
        navigate(&target, replace());
        on_done.run(());
    });
    view! { <SetupWizard on_done=done/> }
}

#[component]
fn SessionView() -> impl IntoView {
    let session = RwSignal::new(Session::Checking);
    let retry = Callback::new(move |()| session.set(Session::Checking));
    provide_context(SessionControl { recheck: retry });
    Effect::new(move |_| {
        if session.get() == Session::Checking {
            spawn_local_scoped_with_cancellation(async move {
                let next = check_session()
                    .await
                    .unwrap_or_else(|error| Session::Error(error.to_string()));
                session.set(next);
            });
        }
    });
    let signed_out = Callback::new(move |()| session.set(Session::Login));
    move || match session.get() {
        Session::Checking => loading().into_any(),
        Session::Login => view! { <LoginForm on_login=retry/> }.into_any(),
        Session::SetupRequired => view! { <SetupGate on_done=retry/> }.into_any(),
        Session::Error(message) => view! { <ConnectionError message retry/> }.into_any(),
        Session::Authenticated { passthrough } => view! {
            <AuthenticatedApp passthrough=passthrough signed_out=signed_out retry=retry/>
        }
        .into_any(),
    }
}

#[component]
fn AuthenticatedApp(
    passthrough: bool,
    signed_out: Callback<()>,
    retry: Callback<()>,
) -> impl IntoView {
    let state = RwSignal::new(State::default());
    let metrics = RwSignal::new(CurrentMetrics::default());
    let speeds = RwSignal::new(VecDeque::new());
    provide_context(AppContext {
        state,
        metrics,
        speeds,
    });
    provide_context(super::dashboard::ReportCache::new());

    let events = Events::start();
    let loaded = [
        RwSignal::new(false),
        RwSignal::new(false),
        RwSignal::new(false),
    ];
    let [state_loaded, settings_loaded, metrics_loaded] = loaded;
    events.on(Topic::State, move |event| {
        if let Event::State(update) = event {
            state.try_set((**update).clone());
            state_loaded.try_set(true);
        }
    });
    events.on(Topic::Settings, move |event| {
        if matches!(event, Event::Settings(_)) {
            settings_loaded.try_set(true);
        }
    });
    events.on(Topic::Metrics, move |event| {
        if let Event::Metrics(update) = event {
            metrics.try_set(update.clone());
            let at = Timestamp::now();
            speeds.try_update(|speeds| {
                while speeds
                    .front()
                    .is_some_and(|first: &SpeedSample| at - first.at > SPEED_WINDOW)
                {
                    speeds.pop_front();
                }
                speeds.push_back(SpeedSample {
                    at,
                    download: update.downloads.in_progress.total_speed,
                    upload: update.uploads.in_progress.total_speed,
                });
            });
            metrics_loaded.try_set(true);
        }
    });
    let status = events.status();
    // The session ended while connected: show the sign-in form.
    Effect::new(move |_| {
        if status.get() == Status::Unauthorized {
            retry.run(());
        }
    });
    // On load, and again after a lost connection.
    Effect::new(move |_| {
        if status.get() == Status::Open {
            spawn_local_scoped_with_cancellation(async move {
                match api::get::<SpeedHistory>("/metrics/speeds").await {
                    Ok(history) => {
                        speeds.try_update(|speeds| backfill(speeds, history, Timestamp::now()));
                    }
                    Err(error) => leptos::logging::warn!("Could not load past speeds: {error}"),
                }
            });
        }
    });
    let location = use_location();
    Effect::new(move |_| {
        location.pathname.track();
        location.search.track();
        let connected = status.get() == Status::Open;
        if !passthrough && connected {
            spawn_local_scoped_with_cancellation(async move {
                match session_info().await {
                    Ok(None) => signed_out.run(()),
                    Ok(Some(_)) => {}
                    Err(error) => leptos::logging::warn!("Could not check session: {error}"),
                }
            });
        }
    });
    let logout_error = RwSignal::new(None::<String>);
    let owner = StoredValue::new(Owner::current().expect("the app has an owner").downgrade());
    let logout = Callback::new(move |()| {
        util::spawn_in(owner, async move {
            match api::delete::<()>("/session").await {
                Ok(()) => signed_out.run(()),
                Err(error) if error.status == 401 => signed_out.run(()),
                Err(error) => logout_error.set(Some(format!(
                    "Could not sign out: {error}. Try logging out again."
                ))),
            }
        });
    });
    let ready = Memo::new(move |_| loaded.iter().all(|loaded| loaded.get()));

    view! {
        {move || if status.get() == Status::Reconnecting {
            view! {
                <div class="container reconnect-banner">
                    <Alert variant="warning" class="reconnect-alert">{move || if ready.get() { "Lost connection to slskr. Reconnecting…" }
                        else { "Could not open the live connection to slskr. Retrying…" }}</Alert>
                </div>
            }.into_any()
        } else if !ready.get() {
            loading().into_any()
        } else {
            ().into_any()
        }}
        {move || logout_error.get().map(|message| view! {
            <div class="container reconnect-banner"><Alert variant="danger">{message}</Alert></div>
        })}
        <Show when=move || ready.get()>
            <AppShell passthrough=passthrough logout=logout/>
        </Show>
    }
}

#[component]
fn HomeRedirect() -> impl IntoView {
    let navigate = use_navigate();
    // Route rendering can hold the URL read lock. Navigate after it returns.
    Effect::new(move |_| navigate("/overview", replace()));
}

#[component]
fn AppShell(passthrough: bool, logout: Callback<()>) -> impl IntoView {
    view! {
        <div class="app">
            <Navigation passthrough logout/>
            <main class="container app-main app-content">
                <Routes fallback=HomeRedirect>
                    <Route path=path!("/overview") view=Dashboard/>
                    <Route path=path!("/searches/:id?") view=Searches/>
                    <Route path=path!("/downloads") view=|| view! {
                        <Transfers direction=TransferDirection::Download/>
                    }/>
                    <Route path=path!("/uploads") view=|| view! {
                        <Transfers direction=TransferDirection::Upload/>
                    }/>
                    <Route path=path!("/rooms") view=Rooms/>
                    <Route path=path!("/chat") view=Chat/>
                    <Route path=path!("/users") view=Users/>
                    <Route path=path!("/browse") view=Browse/>
                    <Route path=path!("/settings/:category?") view=SettingsPage/>
                    <Route path=path!("/system/files/:root") view=System/>
                    <Route path=path!("/system/:tab?") view=System/>
                </Routes>
            </main>
        </div>
    }
}

/// Whether `path` (an app path such as `/system`) is the current page or one below it.
fn is_current(current: &str, base: &str, path: &str) -> bool {
    let current = current
        .strip_prefix(base)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .unwrap_or(current);
    current == path
        || current
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `current` is a page of the main navigation section at `path`.
fn in_section(current: &str, base: &str, path: &str) -> bool {
    is_current(current, base, path) || (path == "/chat" && is_current(current, base, "/rooms"))
}

/// A main navigation tab. It returns to where its section was left in this browser tab
/// (the browsed user and folder, the open search, the System tab, ...); on its own
/// section it leads to the section's start.
#[component]
fn NavLink(path: &'static str, icon: &'static str, label: &'static str) -> impl IntoView {
    let base = config::url_base();
    let root = format!("{base}{path}");
    let key = format!("slskr.location{path}");
    let location = use_location();
    let active = {
        let base = base.clone();
        Memo::new(move |_| {
            location
                .pathname
                .with(|current| in_section(current, &base, path))
        })
    };
    {
        let (base, key) = (base.clone(), key.clone());
        Effect::new(move |_| {
            let pathname = location.pathname.get();
            let search = location.search.get();
            if active.get() {
                document().set_title(&format!("{label} · slskr"));
                let relative = pathname.strip_prefix(base.as_str()).unwrap_or(&pathname);
                let search = if search.is_empty() || search.starts_with('?') {
                    search
                } else {
                    format!("?{search}")
                };
                util::set_session_item(&key, &format!("{relative}{search}"));
            }
        });
    }
    let href = move || {
        if active.get() {
            return root.clone();
        }
        util::session_item(&key)
            .filter(|left| {
                let pathname = left.split('?').next().unwrap_or_default();
                in_section(pathname, "", path)
            })
            .map_or_else(|| root.clone(), |left| format!("{base}{left}"))
    };
    // `<A>` sets `aria-current` itself; the class keeps the active look independent of it.
    view! {
        <A href=href attr:class=move || if active.get() { "tabs__tab is-active" } else { "tabs__tab" }>
            <Icon name=icon/>
            <span>{label}</span>
        </A>
    }
}

#[component]
fn Navigation(passthrough: bool, logout: Callback<()>) -> impl IntoView {
    let AppContext { state, .. } = expect_context();
    let canary = Memo::new(move |_| state.with(|state| state.version.is_canary));
    let running = Signal::derive(move || state.with(|state| format!("v{}", state.version.current)));
    let build = Signal::derive(move || state.with(|state| state.version.full.clone()));
    let pending = Memo::new(move |_| {
        state.with(|state| {
            state.pending_reconnect || state.pending_restart || state.shares.scan_pending
        })
    });
    let version = Memo::new(move |_| {
        state.with(|state| {
            state.version.is_update_available.unwrap_or(false).then(|| {
                (
                    state.version.current.clone(),
                    state.version.latest.clone().unwrap_or_default(),
                )
            })
        })
    });
    let base = config::url_base();
    let location = use_location();
    let settings_active = {
        let base = base.clone();
        Memo::new(move |_| {
            location
                .pathname
                .with(|current| is_current(current, &base, "/settings"))
        })
    };
    Effect::new(move |_| {
        if settings_active.get() {
            document().set_title("Settings · slskr");
        }
    });
    on_cleanup(|| document().set_title("slskr"));
    let info_href = format!("{base}/system/info");
    let settings_href = format!("{base}/settings");
    view! {
        <header class="container app-header">
            <div class="app-header__bar">
                <Brand href=format!("{base}/overview") version=running title=build/>
                <div class="app-header__actions">
                    <Show when=move || canary.get()>
                        <span class="badge badge--amber hide-sm"><Icon name="flask-conical"/>"Canary"</span>
                    </Show>
                    <Show when=move || pending.get()>
                        <A href=info_href.clone() attr:class="btn btn--sm pending-action"
                            attr:title="Pending action" attr:aria-label="Pending action">
                            <Icon name="circle-alert" class="text-warning"/>
                            <span class="hide-sm">"Pending action"</span>
                        </A>
                    </Show>
                    {move || version.get().map(|(current, latest)| view! {
                        <Modal size="sm" title="New version"
                            trigger=|| view! {
                                <button type="button" class="btn btn--sm" title="New version" aria-label="New version">
                                    <Icon name="megaphone" class="text-warning"/>
                                    <span class="hide-sm">"New version"</span>
                                </button>
                            }
                            content=format!("You are running {current}. Version {latest} is available.")
                            actions=vec![ModalAction::new("Close")]/>
                    })}
                    <ConnectButton state=state/>
                    <ThemeToggle/>
                    <A href=settings_href attr:class="btn btn--icon settings-link"
                        attr:aria-label="Settings" attr:title="Settings"
                        attr:aria-current=move || settings_active.get().then_some("page")>
                        <Icon name="settings"/>
                    </A>
                    <Show when=move || !passthrough>
                        <Modal size="sm" title="Log out?"
                            trigger=|| view! { <button type="button" class="btn logout-button">"Logout"</button> }
                            content="You will need your username and password to sign in again."
                            actions=vec![
                                ModalAction::new("Cancel"),
                                ModalAction::new("Log out").negative().on_click(move || logout.run(())),
                            ]/>
                    </Show>
                </div>
            </div>
            <div class="app-nav-row">
                <nav class="tabs app-nav navigation" aria-label="Main navigation">
                    <NavLink path="/overview" icon="gauge" label="Overview"/>
                    <NavLink path="/searches" icon="search" label="Search"/>
                    <NavLink path="/downloads" icon="download" label="Downloads"/>
                    <NavLink path="/uploads" icon="upload" label="Uploads"/>
                    <NavLink path="/browse" icon="folder-open" label="Browse"/>
                    <NavLink path="/users" icon="users" label="Users"/>
                    <NavLink path="/chat" icon="messages-square" label="Chat"/>
                    <NavLink path="/system" icon="server" label="System"/>
                </nav>
            </div>
        </header>
    }
}

#[component]
fn ConnectButton(state: RwSignal<State>) -> impl IntoView {
    let pending = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let connected = Memo::new(move |_| state.with(|state| state.server.state.is_connected()));
    // (dot status, text, busy)
    let status = Memo::new(move |_| {
        state.with(|state| {
            if state.server.state.is_connected() {
                let dot = if state.pending_reconnect {
                    "away"
                } else {
                    "online"
                };
                (dot, "Connected", false)
            } else if matches!(
                state.server.state,
                ConnectionState::Connecting | ConnectionState::LoggingIn
            ) {
                ("away", "Connecting", true)
            } else if state.connection_watchdog.is_attempting_connection {
                ("away", "Waiting to reconnect", false)
            } else {
                ("offline", "Disconnected", false)
            }
        })
    });
    Effect::new(move |_| {
        if !pending.get() {
            return;
        }
        let connected = connected.get_untracked();
        spawn_local_scoped_with_cancellation(async move {
            let result = if connected {
                let body = serde_json::json!({"message": "client disconnected from web UI"});
                api::post::<_, serde_json::Value>("/server/disconnect", &body).await
            } else {
                api::post_empty::<serde_json::Value>("/server/connect").await
            };
            if let Err(err) = result {
                error.set(Some(err.message));
            }
            pending.set(false);
        });
    });
    let hint = move || {
        if status.get().2 {
            return "Connecting to Soulseek".to_owned();
        }
        let action = if connected.get() {
            "click to disconnect"
        } else {
            "click to connect"
        };
        format!("Soulseek: {} ({action})", status.get().1)
    };
    view! {
        <button type="button" class="btn connection" title=hint aria-label=hint
            disabled=move || pending.get() || status.get().2 on:click=move |_| {
                error.set(None);
                pending.set(true);
            }>
            {move || {
                let (dot, _, busy) = status.get();
                if busy || pending.get() {
                    view! { <span class="spinner" aria-hidden="true"></span> }.into_any()
                } else {
                    view! { <StatusDot status=dot/> }.into_any()
                }
            }}
            <span class="connection__text">{move || status.get().1}</span>
        </button>
        {move || error.get().map(|message| view! {
            <span class="connection-error" role="alert">{message}</span>
        })}
    }
}

#[component]
pub fn App() -> impl IntoView {
    let base = config::url_base();
    theme::install();
    view! {
        <Router base=base>
            <SessionView/>
        </Router>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backfill_keeps_what_the_daemon_does_not_know() {
        let sample = |second, download| SpeedSample {
            at: Timestamp::from_second(second).unwrap(),
            download,
            upload: 0.0,
        };
        let live = [(100, 1.0), (500, 1.0), (590, 1.0), (601, 1.0)];
        let mut speeds: VecDeque<_> = live.map(|(at, speed)| sample(at, speed)).into();
        // The daemon's clock is an hour ahead.
        let history = SpeedHistory {
            now: Timestamp::from_second(4200).unwrap(),
            samples: vec![sample(4180, 2.0), sample(4190, 2.0), sample(4200, 2.0)],
        };
        backfill(&mut speeds, history, Timestamp::from_second(600).unwrap());
        let expected = [(500, 1.0), (580, 2.0), (590, 2.0), (600, 2.0), (601, 1.0)];
        assert_eq!(speeds, expected.map(|(at, speed)| sample(at, speed)));
    }
}
