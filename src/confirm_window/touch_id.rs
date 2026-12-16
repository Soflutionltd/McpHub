//! Optional, window-local shortcut for the same action as the Allow button.
//! This is never used for pairing codes or for the separate owner check.

use super::UserEvent;
use block2::RcBlock;
use objc2::{msg_send, rc::Retained, runtime::Bool};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindow};
use objc2_foundation::{NSBundle, NSError, NSPoint, NSRect, NSSize, NSString};
use objc2_local_authentication::{LABiometryType, LAContext, LAPolicy};
use tao::{event_loop::EventLoopProxy, platform::macos::WindowExtMacOS, window::Window};

const POLICY: LAPolicy = LAPolicy::DeviceOwnerAuthenticationWithBiometrics;

pub(super) enum Input {
    Layout,
    Focus(bool),
    Reply(u64, bool),
}

/// One context per foreground attempt. Dropping it cancels Apple's evaluation.
/// The generation distinguishes replies already queued before cancellation.
pub(super) struct Session<T> {
    requires_code: bool,
    ready: bool,
    generation: u64,
    active: Option<T>,
}

impl<T> Session<T> {
    pub fn new(requires_code: bool) -> Self {
        Self {
            requires_code,
            ready: false,
            generation: 0,
            active: None,
        }
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn handle(
        &mut self,
        input: Input,
        foreground: bool,
        start: impl FnOnce(u64) -> Option<T>,
    ) -> bool {
        if self.requires_code {
            return false;
        }
        match input {
            Input::Layout if self.ready => return false,
            Input::Layout => self.ready = true,
            Input::Focus(false) => {
                self.cancel();
                return false;
            }
            Input::Focus(true) => {}
            Input::Reply(id, success) => {
                return id == self.generation
                    && self.active.take().is_some()
                    && success
                    && foreground;
            }
        }
        if self.ready && foreground && self.active.is_none() {
            self.generation += 1;
            self.active = start(self.generation);
        }
        false
    }
}

pub(super) struct TouchId {
    context: Retained<LAContext>,
    view: Retained<NSView>,
}

impl TouchId {
    pub fn start(
        window: &Window,
        proxy: EventLoopProxy<UserEvent>,
        id: u64,
        label: &str,
    ) -> Option<Self> {
        if !objc2::available!(macos = 12.0) {
            return None;
        }
        // SAFETY: Tao owns this NSWindow for the duration of the main-thread call.
        let native = unsafe { window.ns_window().cast::<NSWindow>().as_ref()? };
        let parent = native.contentView()?;
        // SAFETY: each attempt has a fresh context. Never reuse a previous Mac unlock.
        let context = unsafe { LAContext::new() };
        unsafe {
            context.setTouchIDAuthenticationAllowableReuseDuration(0.0);
            context.canEvaluatePolicy_error(POLICY).ok()?;
            if context.biometryType() != LABiometryType::TouchID {
                return None;
            }
        }

        // Load on demand: linking this framework unconditionally would prevent the
        // entire daemon from launching on Macs older than Monterey.
        let bundle = NSBundle::bundleWithPath(&NSString::from_str(
            "/System/Library/Frameworks/LocalAuthenticationEmbeddedUI.framework",
        ))?;
        // SAFETY: fixed system framework, LAAuthenticationView is an NSView subclass.
        // initWithContext: binds evaluation to this view instead of a modal sheet.
        let view: Retained<NSView> = unsafe {
            if !bundle.load() {
                return None;
            }
            let class = bundle.classNamed(&NSString::from_str("LAAuthenticationView"))?;
            let allocated: objc2::rc::Allocated<NSView> = msg_send![class, alloc];
            let view: Option<Retained<NSView>> = msg_send![allocated, initWithContext: &*context];
            view?
        };
        // Top right, opposite the traffic lights. Keep the icon anchored when
        // expanding details changes the height of the WebKit content.
        let size = parent.bounds().size;
        let (y, mask) = if parent.isFlipped() {
            (6.0, NSAutoresizingMaskOptions::ViewMaxYMargin)
        } else {
            (
                size.height - 46.0,
                NSAutoresizingMaskOptions::ViewMinYMargin,
            )
        };
        view.setFrame(NSRect::new(
            NSPoint::new(size.width - 54.0, y),
            NSSize::new(40.0, 40.0),
        ));
        view.setAutoresizingMask(mask);
        parent.addSubview(&view);

        let reason = NSString::from_str(&format!("McpHub · {label}"));
        let reply = RcBlock::new(move |ok: Bool, error: *mut NSError| {
            let _ = proxy.send_event(UserEvent::TouchId(id, ok.as_bool() && error.is_null()));
        });
        // SAFETY: the view is attached, the context is retained, and the reply
        // only posts an event from Apple's private queue to the main thread.
        unsafe { context.evaluatePolicy_localizedReason_reply(POLICY, &reason, &reply) };
        Some(Self { context, view })
    }
}

impl Drop for TouchId {
    fn drop(&mut self) {
        // SAFETY: the UI thread owns both objects until after cancellation.
        unsafe { self.context.invalidate() };
        self.view.removeFromSuperview();
    }
}

#[cfg(test)]
mod tests {
    use super::{Input::*, Session};

    #[test]
    fn code_prompts_never_start_or_accept_biometrics() {
        let mut session = Session::<()>::new(true);
        for event in [Layout, Focus(true), Reply(0, true), Reply(1, true)] {
            assert!(!session.handle(event, true, |_| panic!("unexpected authentication")));
        }
    }

    #[test]
    fn only_a_current_visible_success_can_approve_once() {
        let mut session = Session::new(false);
        assert!(!session.handle(Focus(true), true, Some));
        assert!(session.active.is_none());
        assert!(!session.handle(Layout, true, Some));
        assert!(!session.handle(Layout, true, Some));
        assert_eq!(session.active, Some(1));
        assert!(!session.handle(Focus(false), false, Some));
        assert!(!session.handle(Reply(1, true), true, Some));
        assert!(!session.handle(Focus(true), true, Some));
        assert!(!session.handle(Reply(1, true), true, Some));
        assert!(session.handle(Reply(2, true), true, Some));
        assert!(!session.handle(Reply(2, true), true, Some));
    }

    #[test]
    fn unavailable_failed_hidden_or_cancelled_attempts_cannot_approve() {
        let mut session = Session::new(false);
        assert!(!session.handle(Layout, true, |_| None));
        assert!(!session.handle(Reply(1, true), true, Some));
        assert!(!session.handle(Focus(true), true, Some));
        assert!(!session.handle(Reply(2, false), true, Some));
        assert!(!session.handle(Reply(2, true), true, Some));
        assert!(!session.handle(Focus(true), true, Some));
        assert!(!session.handle(Reply(3, true), false, Some));
        assert!(!session.handle(Focus(true), true, Some));
        session.cancel();
        assert!(!session.handle(Reply(4, true), true, Some));
    }
}
