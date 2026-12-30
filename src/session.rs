use std::{
    io::{Write, stdin},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::{WebViewBuilder, cookie::Cookie};

use crate::backup::Keys;

const HOME: &str = "https://www.facebook.com/messages/";
const COOKIES: [&str; 5] = ["c_user", "xs", "datr", "sb", "fr"];

const KEYS_SCRIPT: &str = r#"
const timer = setInterval(async () => {
  try {
    const db = await require('EBDeps').getDeps().getLSDB();
    const ql = require('ReQL'), i64 = require('I64');
    const rows = name => ql.toArrayAsync(ql.fromTableAscending(db.tables[name]));
    const base64 = blob => btoa(String.fromCharCode(...new Uint8Array(blob)));
    const confirmed = row => i64.to_string(row.authorityLevel) === '80';
    const state = (await rows('secure_encrypted_backups_client_state')).find(confirmed);
    const epochs = (await rows('secure_encrypted_backups_epochs')).filter(confirmed);
    const device = state?.deviceId && i64.to_string(state.deviceId);
    if (!device || device === '0' || !epochs.length) return;
    clearInterval(timer);
    window.ipc.postMessage(JSON.stringify({
      user: String(require('CurrentUserInitialData').USER_ID),
      device,
      mailbox: base64(state.mailboxRootKeyBlob),
      ocmf: base64(state.ocmfClientStateBlob),
      epochs: epochs.map(epoch => ({
        id: i64.to_string(epoch.epochId),
        name: new TextDecoder().decode(epoch.epochAnonIdBlob),
        key: base64(epoch.epochRootKeyBlob),
      })),
    }));
  } catch {}
}, 1000);
"#;

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub cookies: String,
    pub user_agent: String,
}

pub fn login() -> Result<Option<Session>> {
    run("--login", b"")
}

pub fn unlock(session: &Session) -> Result<Option<Keys>> {
    run("--unlock", &serde_json::to_vec(session)?)
}

fn run<T: DeserializeOwned>(mode: &str, input: &[u8]) -> Result<Option<T>> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg(mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("Could not open the Facebook window")?;
    child.stdin.take().context("No connection to the Facebook window")?.write_all(input)?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("The Facebook window ended with an error");
    }
    if output.stdout.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&output.stdout)?))
}

pub fn run_window(unlock: bool) -> Result<()> {
    let session: Option<Session> =
        if unlock { Some(serde_json::from_reader(stdin())?) } else { None };
    let event_loop = EventLoopBuilder::<String>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title(if unlock {
            "RustMess: enter your Messenger PIN, the window closes by itself"
        } else {
            "RustMess: sign in to Facebook"
        })
        .with_inner_size(LogicalSize::new(980., 760.))
        .build(&event_loop)?;
    let builder = WebViewBuilder::new()
        .with_incognito(true)
        .with_initialization_script(if unlock {
            KEYS_SCRIPT
        } else {
            "window.ipc.postMessage(navigator.userAgent)"
        })
        .with_ipc_handler(move |request| {
            if request.uri().host() == Some("www.facebook.com") {
                proxy.send_event(request.into_body()).ok();
            }
        })
        .with_url(if unlock { "about:blank" } else { HOME });
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().context("No GTK container")?;
        builder.build_gtk(vbox)?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;
    if let Some(session) = session {
        for (name, value) in session.cookies.split("; ").filter_map(|c| c.split_once('=')) {
            let cookie = Cookie::build((name, value)).domain(".facebook.com").path("/");
            webview.set_cookie(&cookie.secure(true).http_only(true).build())?;
        }
        webview.load_url(HOME)?;
    }

    let mut user_agent = String::new();
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1));
        match event {
            Event::UserEvent(keys) if unlock => {
                print!("{keys}");
                *flow = ControlFlow::Exit;
            }
            Event::UserEvent(agent) => user_agent = agent,
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                *flow = ControlFlow::Exit;
            }
            Event::NewEvents(_) if !user_agent.is_empty() => {
                if let Some(cookies) = signed_in(&webview) {
                    let session = Session { cookies, user_agent: user_agent.clone() };
                    print!("{}", serde_json::to_string(&session).unwrap_or_default());
                    *flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}

fn signed_in(webview: &wry::WebView) -> Option<String> {
    if !webview.url().ok()?.starts_with(HOME) {
        return None;
    }
    let all = webview.cookies_for_url(HOME).ok()?;
    let kept: Vec<_> = all.iter().filter(|c| COOKIES.contains(&c.name())).collect();
    let has = |name| kept.iter().any(|c| c.name() == name);
    (has("c_user") && has("xs")).then(|| {
        kept.iter().map(|c| format!("{}={}", c.name(), c.value())).collect::<Vec<_>>().join("; ")
    })
}
