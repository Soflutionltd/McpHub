//! McpHub's own confirmation window (macOS and Windows), drawn in the system web view.
//!
//! The daemon runs in the background: on recent macOS a background process may not bring a
//! window to the front, so the old `display dialog` opened behind the user's windows and timed
//! out unseen. This window floats above every other one, on every desktop, without having to
//! take focus. It runs in a child process (`McpHub _confirm_window`): a window needs the main
//! thread, which the daemon's async runtime already owns.
//!
//! The request arrives as JSON on stdin and is shown with `textContent` only: nothing a server
//! wrote can become markup or script. The answer is one line on stdout.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod touch_id;

/// What the window shows. Every field is plain text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowRequest {
    #[serde(default)]
    pub french: bool,
    pub heading: String,
    pub summary: String,
    pub details: String,
    pub deny: String,
    pub allow: String,
    /// Asks the user to type a code before allowing.
    pub code: bool,
    pub timeout_secs: u64,
}

const WIDTH: f64 = 420.0;
const MIN_HEIGHT: f64 = 300.0;
const MAX_HEIGHT: f64 = 680.0;
const PAGE: &str = include_str!("confirm_window.html");

/// The page with the request inlined as a JSON literal; `<` is escaped so no value can close
/// the script element.
pub fn page(request: &WindowRequest) -> String {
    let json = serde_json::to_string(request)
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c");
    let (language, details, timer) = if request.french {
        ("fr", "Détails", "Refus automatique dans ")
    } else {
        ("en", "Details", "Automatic denial in ")
    };
    PAGE.replace("__LANG__", language)
        .replace("__DETAILS__", details)
        .replace("__TIMER__", timer)
        .replace("__REQUEST__", &json)
}

/// The answer line written on stdout, also used by the daemon to read it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowAnswer {
    Allow,
    Deny,
    Timeout,
    Code(String),
}

impl WindowAnswer {
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim_end_matches(['\r', '\n']) {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            "timeout" => Some(Self::Timeout),
            other => other
                .strip_prefix("code:")
                .map(|code| Self::Code(code.trim().to_string())),
        }
    }

    fn from_page(body: &str, requires_code: bool) -> Option<Self> {
        Self::parse(body).filter(|answer| match answer {
            Self::Allow => !requires_code,
            Self::Code(code) => requires_code && !code.is_empty(),
            Self::Deny => true,
            Self::Timeout => false,
        })
    }

    fn before_deadline(&self, deadline: Instant) -> &Self {
        if Instant::now() >= deadline {
            &Self::Timeout
        } else {
            self
        }
    }

    fn line(&self) -> String {
        match self {
            Self::Allow => "allow".into(),
            Self::Deny => "deny".into(),
            Self::Timeout => "timeout".into(),
            Self::Code(code) => format!("code:{}", code),
        }
    }
}

enum UserEvent {
    Answer(WindowAnswer),
    Height(f64),
    #[cfg(target_os = "macos")]
    TouchId(u64, bool),
}

/// Entry point of `McpHub _confirm_window`: reads the request, shows the window, prints the
/// answer and exits. Exit code 2 means no window could be shown.
pub fn run_cli() -> i32 {
    let mut raw = String::new();
    if let Err(error) = std::io::stdin().take(1 << 20).read_to_string(&mut raw) {
        eprintln!("[McpHub][CONFIRM] request unreadable: {}", error);
        return 2;
    }
    let request: WindowRequest = match serde_json::from_str(&raw) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("[McpHub][CONFIRM] request invalid: {}", error);
            return 2;
        }
    };
    match show(request, None) {
        Ok(never) => match never {},
        Err(error) => {
            eprintln!("[McpHub][CONFIRM] window unavailable: {}", error);
            2
        }
    }
}

/// Writes the one answer and ends the process. The deadline thread and the window may both
/// get here: only the first one writes.
fn answer_and_exit(answer: &WindowAnswer, deadline: Instant) -> ! {
    static ANSWERED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    let mut answered = ANSWERED.lock().unwrap_or_else(|error| error.into_inner());
    if *answered {
        drop(answered);
        loop {
            std::thread::park();
        }
    }
    *answered = true;
    let answer = answer.before_deadline(deadline);
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{}", answer.line());
    let _ = stdout.flush();
    std::process::exit(0)
}

pub fn run_form() -> i32 {
    let Ok(question) =
        serde_json::from_reader::<_, serde_json::Value>(std::io::stdin().take(65536))
    else {
        return 2;
    };
    let html = include_str!("form.html")
        .replace("__FORM__", &question.to_string().replace('<', "\\u003c"));
    let request = WindowRequest {
        french: false,
        heading: String::new(),
        details: String::new(),
        summary: String::new(),
        deny: String::new(),
        allow: String::new(),
        code: true,
        timeout_secs: 90,
    };
    match show(request, Some(html)) {
        Ok(never) => match never {},
        Err(_) => 2,
    }
}

fn show(request: WindowRequest, form: Option<String>) -> Result<std::convert::Infallible, String> {
    use tao::dpi::{LogicalPosition, LogicalSize};
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::window::WindowBuilder;

    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        // No Dock icon and no menu bar: a prompt, not an application.
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = &mut event_loop;

    let builder = WindowBuilder::new()
        .with_title("McpHub")
        .with_inner_size(LogicalSize::new(WIDTH, MIN_HEIGHT))
        .with_resizable(false)
        .with_minimizable(false)
        .with_maximizable(false)
        .with_always_on_top(true)
        .with_visible_on_all_workspaces(true)
        .with_visible(false);
    #[cfg(target_os = "macos")]
    let builder = {
        use tao::platform::macos::WindowBuilderExtMacOS;
        builder
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true)
    };
    let window = builder
        .build(&event_loop)
        .map_err(|error| error.to_string())?;
    if let Some(monitor) = window
        .current_monitor()
        .or_else(|| event_loop.primary_monitor())
    {
        let scale = monitor.scale_factor();
        let size = monitor.size().to_logical::<f64>(scale);
        let origin = monitor.position().to_logical::<f64>(scale);
        window.set_outer_position(LogicalPosition::new(
            origin.x + (size.width - WIDTH) / 2.0,
            origin.y + size.height * 0.28,
        ));
    }

    let proxy = event_loop.create_proxy();
    let requires_code = request.code;
    let webview = wry::WebViewBuilder::new()
        .with_html(form.unwrap_or_else(|| page(&request)))
        .with_devtools(false)
        // The page never leaves itself: no link, no redirect, no new window.
        .with_navigation_handler(|url| url == "about:blank" || url.starts_with("data:"))
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_ipc_handler(move |message| {
            let body = message.body();
            let event = if let Some(height) = body.strip_prefix("height:") {
                height.trim().parse::<f64>().ok().map(UserEvent::Height)
            } else {
                WindowAnswer::from_page(body, requires_code).map(UserEvent::Answer)
            };
            if let Some(event) = event {
                let _ = proxy.send_event(event);
            }
        })
        .build(&window)
        .map_err(|error| error.to_string())?;

    // The deadline runs on its own thread: macOS slows the timers of a process started in the
    // background, and the window's own timer could fire late or never.
    let deadline = Instant::now() + Duration::from_secs(request.timeout_secs.clamp(10, 900));
    std::thread::spawn(move || {
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            std::thread::sleep(left.min(Duration::from_millis(500)));
        }
        answer_and_exit(&WindowAnswer::Timeout, deadline)
    });
    #[cfg(target_os = "macos")]
    let auth_proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    let mut auth = touch_id::Session::new(requires_code);
    // Shown at once: the page only adjusts the height afterwards.
    window.set_visible(true);
    window.set_focus();
    event_loop.run(move |event, _, control_flow| {
        let _ = &webview;
        *control_flow = ControlFlow::Wait;
        #[cfg(target_os = "macos")]
        let biometric = match &event {
            Event::UserEvent(UserEvent::Height(_)) => Some(touch_id::Input::Layout),
            Event::WindowEvent {
                event: WindowEvent::Focused(focused),
                ..
            } => Some(touch_id::Input::Focus(*focused)),
            Event::UserEvent(UserEvent::TouchId(id, success)) => {
                Some(touch_id::Input::Reply(*id, *success))
            }
            _ => None,
        };
        #[cfg(target_os = "macos")]
        if let Some(input) = biometric {
            let foreground =
                window.is_focused() && window.is_visible() && Instant::now() < deadline;
            if auth.handle(input, foreground, |id| {
                touch_id::TouchId::start(&window, auth_proxy.clone(), id, &request.allow)
            }) {
                answer_and_exit(&WindowAnswer::Allow, deadline);
            }
        }
        let answer = match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => WindowAnswer::Deny,
            Event::UserEvent(UserEvent::Answer(answer)) => answer,
            Event::UserEvent(UserEvent::Height(height)) => {
                window.set_inner_size(LogicalSize::new(
                    WIDTH,
                    height.clamp(MIN_HEIGHT, MAX_HEIGHT),
                ));
                return;
            }
            _ => return,
        };
        #[cfg(target_os = "macos")]
        auth.cancel();
        answer_and_exit(&answer, deadline)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_answers_must_match_the_prompt() {
        assert_eq!(
            WindowAnswer::from_page("allow", false),
            Some(WindowAnswer::Allow)
        );
        assert_eq!(WindowAnswer::from_page("allow", true), None);
        assert_eq!(WindowAnswer::from_page("code: ", true), None);
        assert_eq!(WindowAnswer::from_page("code:123", false), None);
        assert_eq!(
            WindowAnswer::from_page("code:123", true),
            Some(WindowAnswer::Code("123".into()))
        );
        for code in [false, true] {
            assert_eq!(
                WindowAnswer::from_page("deny", code),
                Some(WindowAnswer::Deny)
            );
            assert_eq!(WindowAnswer::from_page("timeout", code), None);
            assert_eq!(WindowAnswer::from_page("touch_id", code), None);
        }
    }

    #[test]
    fn late_approval_cannot_win_a_race_with_the_timer() {
        let now = Instant::now();
        assert_eq!(
            WindowAnswer::Allow.before_deadline(now),
            &WindowAnswer::Timeout
        );
        assert_eq!(
            WindowAnswer::Allow.before_deadline(now + Duration::from_secs(60)),
            &WindowAnswer::Allow
        );
    }

    #[test]
    fn answers_read_back_as_written() {
        for answer in [
            WindowAnswer::Allow,
            WindowAnswer::Deny,
            WindowAnswer::Timeout,
            WindowAnswer::Code("A1B2".into()),
        ] {
            assert_eq!(WindowAnswer::parse(&answer.line()), Some(answer));
        }
        assert_eq!(WindowAnswer::parse("allow\r\n"), Some(WindowAnswer::Allow));
        assert_eq!(WindowAnswer::parse("yes"), None);
    }

    #[test]
    fn confirmation_page_matches_the_requested_language() {
        for (french, lang, details, timer) in [
            (false, "en", "Details", "Automatic denial in "),
            (true, "fr", "Détails", "Refus automatique dans "),
        ] {
            let html = page(&WindowRequest {
                french,
                heading: String::new(),
                summary: String::new(),
                details: String::new(),
                deny: String::new(),
                allow: String::new(),
                code: false,
                timeout_secs: 60,
            });
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert!(html.contains(&format!("<summary>{details}</summary>")));
            assert!(html.contains(timer));
        }
    }

    #[test]
    fn nothing_from_a_request_can_close_the_script() {
        let html = page(&WindowRequest {
            french: true,
            heading: "</script><script>alert(1)</script>".into(),
            summary: "<b>x</b>".into(),
            details: String::new(),
            deny: "Refuser".into(),
            allow: "Autoriser".into(),
            code: false,
            timeout_secs: 60,
        });
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(!html.contains("__REQUEST__"));
        assert!(html.contains("\\u003c/script>"));
    }
}
