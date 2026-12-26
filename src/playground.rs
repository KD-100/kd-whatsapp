//! WhatsApp's own web page in a window of its own, with a sign-in of its own.
//! Nothing here reads or changes the page.
use anyhow::{Context, Result, anyhow};
use muda::{Menu, PredefinedMenuItem, Submenu};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::{NewWindowResponse, WebViewBuilder, WebViewBuilderExtDarwin, WebViewExtDarwin};

const HOME: &str = "https://web.whatsapp.com/";
/// WhatsApp turns away browsers it doesn't know. This is the engine it runs in.
const AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

enum Ask {
    Show,
    Chat(String),
    Quit,
}

fn data(id: &str) -> Result<[u8; 16]> {
    Ok(*uuid::Uuid::parse_str(id).context("not a window id")?.as_bytes())
}

pub fn run(id: &str, label: &str) -> Result<()> {
    let id = data(id)?;
    let mut events = EventLoopBuilder::<Ask>::with_user_event().build();
    let ask = events.create_proxy();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let _ = match line.split_once(' ') {
                Some(("chat", number)) if number.bytes().all(|b| b.is_ascii_digit()) => ask.send_event(Ask::Chat(number.into())),
                _ => ask.send_event(Ask::Show),
            };
        }
        // KDCode closed.
        let _ = ask.send_event(Ask::Quit);
    });

    // Without this menu, copy and paste have no keys.
    let menu = Menu::new();
    let app = Submenu::new("WhatsApp Web", true);
    app.append_items(&[&PredefinedMenuItem::hide(None), &PredefinedMenuItem::separator(), &PredefinedMenuItem::quit(None)])?;
    let edit = Submenu::new("Edit", true);
    edit.append_items(&[
        &PredefinedMenuItem::undo(None),
        &PredefinedMenuItem::redo(None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::cut(None),
        &PredefinedMenuItem::copy(None),
        &PredefinedMenuItem::paste(None),
        &PredefinedMenuItem::select_all(None),
    ])?;
    let window_menu = Submenu::new("Window", true);
    window_menu.append_items(&[&PredefinedMenuItem::minimize(None), &PredefinedMenuItem::close_window(None)])?;
    menu.append_items(&[&app, &edit, &window_menu])?;

    use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
    events.set_activation_policy(ActivationPolicy::Regular);
    let window = WindowBuilder::new()
        .with_title(format!("WhatsApp Web, {label}"))
        .with_inner_size(LogicalSize::new(1120.0, 780.0))
        .with_min_inner_size(LogicalSize::new(520.0, 420.0))
        .build(&events)?;
    let page = WebViewBuilder::new()
        .with_data_store_identifier(id)
        .with_user_agent(AGENT)
        .with_url(HOME)
        .with_navigation_handler(|url| {
            let fine = inside(&url);
            if !fine {
                outside(&url);
            }
            fine
        })
        .with_new_window_req_handler(|url, _| {
            outside(&url);
            NewWindowResponse::Deny
        })
        .with_download_started_handler(|_, path| {
            let name = path.file_name().map(PathBuf::from).unwrap_or_else(|| "WhatsApp file".into());
            match std::env::var_os("HOME") {
                Some(home) => {
                    *path = free(&Path::new(&home).join("Downloads"), &name);
                    true
                }
                None => false,
            }
        })
        .build(&window)
        .map_err(|e| anyhow!("the window couldn't be made: {e}"))?;

    events.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                menu.init_for_nsapp();
                window.set_focus();
            }
            Event::UserEvent(Ask::Show) => {
                window.set_minimized(false);
                window.set_focus();
            }
            Event::UserEvent(Ask::Chat(number)) => {
                let _ = page.load_url(&format!("{HOME}send?phone={number}"));
                window.set_minimized(false);
                window.set_focus();
            }
            Event::UserEvent(Ask::Quit) | Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *flow = ControlFlow::Exit,
            _ => {}
        }
    });
}

fn inside(url: &str) -> bool {
    url == "https://web.whatsapp.com" || url.starts_with(HOME) || url.starts_with("blob:https://web.whatsapp.com/") || url == "about:blank"
}

/// Links go to the user's browser. Anything but a web address is dropped.
fn outside(url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        let _ = std::process::Command::new("/usr/bin/open").arg(url).stdin(std::process::Stdio::null()).status();
    }
}

fn free(folder: &Path, name: &Path) -> PathBuf {
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let ending = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..)
        .map(|n| folder.join(if n == 1 { format!("{stem}{ending}") } else { format!("{stem} {n}{ending}") }))
        .find(|path| !path.exists())
        .unwrap_or_else(|| folder.join(name))
}

/// Deletes the sign-in and everything else a window kept.
pub fn forget(id: &str) -> Result<()> {
    let id = data(id)?;
    use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
    let mut events = EventLoopBuilder::<bool>::with_user_event().build();
    events.set_activation_policy(ActivationPolicy::Prohibited);
    // WebKit crashes when it reports back without ever having had a page.
    let window = WindowBuilder::new().with_visible(false).build(&events)?;
    let page = WebViewBuilder::new().with_incognito(true).with_html("").build(&window).map_err(|e| anyhow!("{e}"))?;
    let done = events.create_proxy();
    let start = Instant::now();
    let mut asked = false;
    events.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200));
        let _keep = &page;
        if !asked {
            asked = true;
            let done = done.clone();
            wry::WebView::remove_data_store(&id, move |result| {
                let _ = done.send_event(result.is_ok());
            });
        }
        if let Event::UserEvent(ok) = event {
            *flow = ControlFlow::ExitWithCode(i32::from(!ok));
        } else if start.elapsed() > Duration::from_secs(15) {
            *flow = ControlFlow::ExitWithCode(1);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_whatsapp_opens_inside() {
        assert!(inside("https://web.whatsapp.com/send?phone=1"));
        assert!(!inside("https://web.whatsapp.com.evil.example/"));
        assert!(!inside("http://web.whatsapp.com/"));
        assert!(!inside("file:///etc/passwd"));
    }
}
