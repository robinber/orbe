//! A single nonactivating panel. `AppKit` events and hotkeys share the main run loop.

mod placement;

use std::{rc::Rc, sync::Once};

use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSApplication, NSApplicationActivationPolicy,
    NSBackingStoreType, NSBezelStyle, NSBox, NSBoxType, NSButton, NSButtonType, NSColor,
    NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventMask, NSEventType, NSFont,
    NSPanel, NSStatusBar, NSStatusBarButton, NSStatusItem, NSStatusWindowLevel, NSTextField,
    NSTextView, NSTitlePosition, NSVariableStatusItemLength, NSView, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, ns_string};
use placement::Placement;

use super::{Display, Kind, Review, State, Voice};
use crate::{Result, voice};

pub(crate) fn application(mtm: MainThreadMarker) -> Result<Retained<NSApplication>> {
    static LAUNCH: Once = Once::new();
    let app = NSApplication::sharedApplication(mtm);
    if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
        && !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory)
    {
        return Err("could not initialize the menu bar".into());
    }
    LAUNCH.call_once(|| app.finishLaunching());
    Ok(app)
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

fn contains(frame: NSRect, point: NSPoint) -> bool {
    (frame.min().x..frame.max().x).contains(&point.x)
        && (frame.min().y..frame.max().y).contains(&point.y)
}

fn rounded(view: &NSView, frame: NSRect, radius: f64, color: &NSColor) -> Retained<NSBox> {
    let shape = NSBox::initWithFrame(NSBox::alloc(view.mtm()), frame);
    shape.setBoxType(NSBoxType::Custom);
    shape.setTitlePosition(NSTitlePosition::NoTitle);
    shape.setBorderWidth(0.0);
    shape.setCornerRadius(radius);
    shape.setFillColor(color);
    view.addSubview(&shape);
    shape
}

fn label(view: &NSView, frame: NSRect, title: bool) -> Retained<NSTextField> {
    let text = NSTextField::labelWithString(ns_string!(""), view.mtm());
    text.setFrame(frame);
    if title {
        text.setFont(Some(&NSFont::boldSystemFontOfSize(14.0)));
        text.setTextColor(Some(&NSColor::whiteColor()));
    } else {
        text.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        text.setTextColor(Some(&NSColor::colorWithWhite_alpha(0.76, 1.0)));
    }
    view.addSubview(&text);
    text
}

struct Details {
    frame: NSRect,
    text: Retained<NSTextView>,
    hint: Retained<NSTextField>,
}

fn details(view: &NSView, frame: NSRect, value: &str) -> Result<Details> {
    let scroll = NSTextView::scrollableTextView(view.mtm());
    scroll.setFrame(frame);
    scroll.setDrawsBackground(false);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    let text = scroll
        .documentView()
        .and_then(|v| v.downcast::<NSTextView>().ok())
        .ok_or("approval text view unavailable")?;
    text.setEditable(false);
    text.setSelectable(false);
    text.setDrawsBackground(false);
    text.setTextContainerInset(NSSize::new(4.0, 7.0));
    text.setString(&NSString::from_str(value));
    text.setTextColor(Some(&NSColor::colorWithWhite_alpha(0.94, 1.0)));
    text.setFont(NSFont::userFixedPitchFontOfSize(13.0).as_deref());
    view.addSubview(&scroll);
    let hint = label(view, rect(21.0, 22.0, 150.0, 16.0), false);
    hint.setStringValue(ns_string!("Scroll for more ↓"));
    hint.setHidden(true);
    Ok(Details { frame, text, hint })
}

#[must_use = "dropping Panel removes the menu bar item and capsule"]
pub(super) struct Panel {
    app: Retained<NSApplication>,
    item: Retained<NSStatusItem>,
    status: Retained<NSStatusBarButton>,
    window: Retained<NSPanel>,
    placement: Placement,
    project: String,
    welcome: Option<String>,
    content: Option<Content>,
    sources: Option<(Rc<Display>, tempfile::TempDir)>,
    last_input: std::time::Instant,
}

struct Content {
    review: Option<Rc<Review>>,
    web: Option<Rc<Display>>,
    summary: Rc<str>,
    error: Option<String>,
    title: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    bars: [Retained<NSBox>; 7],
    buttons: Vec<(Retained<NSButton>, String)>,
    details: Option<Details>,
    shown: f64,
    label: &'static str,
}

fn same_display(left: Option<&Rc<Display>>, right: Option<&Rc<Display>>) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn should_rebuild(
    state: &State,
    old_review: Option<&Rc<Review>>,
    old_error: Option<&str>,
    old_summary: &str,
    old_web: Option<&Rc<Display>>,
    web: Option<&Rc<Display>>,
) -> bool {
    if state.needs_refresh(old_review, old_error) {
        return true;
    }
    // Never tear down an active approval card for unrelated summary/web updates,
    // which would re-enable clicked buttons and reset scroll position.
    if old_review.is_some() {
        return false;
    }
    old_summary != state.summary.borrow().as_ref() || !same_display(old_web, web)
}

fn clamped_size(desired: (f64, f64), visible: NSSize) -> (f64, f64) {
    let max_w = (visible.width - 24.0)
        .max(228.0)
        .min(visible.width.max(1.0));
    let max_h = (visible.height - 32.0)
        .max(56.0)
        .min(visible.height.max(1.0));
    (desired.0.min(max_w), desired.1.min(max_h))
}

fn subtitle_text(
    project: &str,
    label: &str,
    has_review: bool,
    web_label: Option<&str>,
    summary: &str,
) -> String {
    let base = if has_review {
        format!("{label} · {project}")
    } else if let Some(web) = web_label {
        format!("{project} · {web}")
    } else {
        project.to_owned()
    };
    if summary.is_empty() {
        base
    } else {
        format!("{base} · {summary}")
    }
}

impl Panel {
    pub(super) fn open(project: Option<&str>) -> Result<Self> {
        let mtm = MainThreadMarker::new().ok_or("the capsule needs the macOS main thread")?;
        let app = application(mtm)?;
        let placement = Placement::restore(mtm);
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect(0.0, 0.0, 228.0, 56.0),
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setAppearance(
            NSAppearance::appearanceNamed(ns_string!("NSAppearanceNameDarkAqua")).as_deref(),
        );
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setBecomesKeyOnlyIfNeeded(true);
        window.setHidesOnDeactivate(false);
        window.setLevel(NSStatusWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        item.setVisible(true);
        let Some(status) = item.button(mtm) else {
            bar.removeStatusItem(&item);
            return Err("menu bar indicator unavailable".into());
        };
        let welcome = if project.is_none() {
            let hint = match voice::shortcut() {
                Ok(shortcut) => format!("Hold {} to speak.", shortcut.escape_debug()),
                Err(error) => format!("Voice unavailable ({error})."),
            };
            let message = format!("{hint}\n{}", voice::NOTICE);
            status.setToolTip(Some(&NSString::from_str(&message)));
            Some(message)
        } else {
            None
        };
        Ok(Self {
            app,
            item,
            status,
            window,
            placement,
            project: project.unwrap_or("Orbe").escape_debug().take(18).collect(),
            welcome,
            content: None,
            sources: None,
            last_input: std::time::Instant::now(),
        })
    }

    pub(super) fn reset_for_retry(&mut self) {
        // A retry can fail with the very same message before the next tick.
        self.content = None;
    }

    pub(super) fn tick_interval(&self, state: &State, has_pending: bool) -> std::time::Duration {
        if has_pending
            || self.placement.dragging()
            || matches!(state.voice.get(), Voice::Listening | Voice::Speaking)
            || self.last_input.elapsed() < std::time::Duration::from_millis(250)
        {
            std::time::Duration::from_millis(16)
        } else if !self.placement.attached || state.voice.get() == Voice::Off {
            std::time::Duration::from_millis(100)
        } else {
            // Keep Carbon global-hotkey delivery snappy while trimming idle wakeups.
            std::time::Duration::from_millis(25)
        }
    }

    pub(super) fn pump(&mut self, state: &State, allow_action: bool) -> Result<Option<String>> {
        if state.voice.get() == Voice::Listening
            && self.welcome.take().is_some()
            && self.content.as_ref().is_some_and(|c| c.review.is_none())
        {
            self.content = None;
        }
        let web = state.displayed_web();
        if self.placement.check_screen(&self.window) {
            if self.content.as_ref().is_some_and(|c| c.review.is_some()) {
                // Keep an active approval card intact across display reattach so
                // already-clicked buttons stay disabled and scroll position holds.
                self.window
                    .setFrameOrigin(self.placement.frame(self.window.frame().size).origin);
                self.window.orderFrontRegardless();
            } else {
                self.content = None;
            }
        }
        if !self
            .sources
            .as_ref()
            .is_some_and(|(active, _)| same_display(Some(active), web.as_ref()))
        {
            self.sources = None;
        }
        if self.content.as_ref().is_none_or(|old| {
            should_rebuild(
                state,
                old.review.as_ref(),
                old.error.as_deref(),
                &old.summary,
                old.web.as_ref(),
                web.as_ref(),
            )
        }) {
            self.content = Some(Content::show(
                &self.window,
                &mut self.placement,
                state.review.borrow().clone(),
                state.error.borrow().clone(),
                self.welcome.as_deref(),
                web,
                state.summary.borrow().clone(),
            )?);
        }
        // A bounded batch leaves time for audio, terminal and network events.
        let past = NSDate::distantPast();
        let content = self.content.as_mut().ok_or("capsule unavailable")?;
        content.update(state, &self.status, &mut self.project);
        for _ in 0..32 {
            let Some(event) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask(u64::MAX),
                Some(&past),
                ns_string!("kCFRunLoopDefaultMode"),
                true,
            ) else {
                // Move only once all mouse events relative to the old frame are drained.
                if let Some(origin) = self.placement.pending.take() {
                    self.window.setFrameOrigin(origin);
                }
                break;
            };
            self.last_input = std::time::Instant::now();
            if event.windowNumber() != self.window.windowNumber()
                || !content.mouse(&event, &self.window, &mut self.placement)
            {
                self.app.sendEvent(&event);
            }
        }
        self.app.updateWindows();
        let click = content.take_click(allow_action);
        if let Some(web) = &content.web {
            match click.as_deref() {
                Some("sources") => {
                    let mut directory = self
                        .sources
                        .take()
                        .filter(|(active, _)| Rc::ptr_eq(active, web))
                        .map(|(_, dir)| dir);
                    let opened = web.open(&mut directory);
                    if let Some(dir) = directory {
                        self.sources = Some((Rc::clone(web), dir));
                    }
                    if opened.is_err() {
                        let text = ns_string!("Could not open web sources");
                        content.subtitle.setStringValue(text);
                        content.subtitle.setToolTip(Some(text));
                    }
                    return Ok(None);
                }
                Some("dismiss") => {
                    state.dismiss_web(web);
                    self.sources = None;
                    return Ok(None);
                }
                _ => {}
            }
        }
        Ok(click)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.item.setVisible(false);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

impl Content {
    fn show(
        window: &NSPanel,
        placement: &mut Placement,
        review: Option<Rc<Review>>,
        error: Option<String>,
        welcome: Option<&str>,
        web: Option<Rc<Display>>,
        summary: Rc<str>,
    ) -> Result<Self> {
        let mtm = window.mtm();
        let visible = placement.visible;
        let desired = if review.is_some() {
            (520.0, 300.0)
        } else if error.is_some() {
            (440.0, 190.0)
        } else if let Some(web) = web.as_deref() {
            (
                if summary.is_empty() { 360.0 } else { 520.0 },
                if matches!(web, Display::Pending) {
                    56.0
                } else {
                    100.0
                },
            )
        } else if welcome.is_some() {
            if summary.is_empty() {
                (380.0, 176.0)
            } else {
                (520.0, 156.0)
            }
        } else if !summary.is_empty() {
            (520.0, 56.0)
        } else {
            (228.0, 56.0)
        };
        let (w, h) = clamped_size(desired, visible.size);
        let frame = rect(0.0, 0.0, w, h);
        let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
        let background = NSColor::colorWithSRGBRed_green_blue_alpha(0.07, 0.07, 0.085, 0.97);
        rounded(
            &view,
            frame,
            if h > 56.0 { 19.0 } else { 28.0 },
            &background,
        );
        let mut content = Self {
            title: label(
                &view,
                rect(86.0, h - 28.0, (w - 130.0).max(1.0), 18.0),
                true,
            ),
            subtitle: label(
                &view,
                rect(86.0, h - 44.0, (w - 130.0).max(1.0), 16.0),
                false,
            ),
            bars: std::array::from_fn(|_| rounded(&view, frame, 2.0, &NSColor::whiteColor())),
            buttons: Vec::new(),
            details: None,
            shown: 0.0,
            review,
            web,
            summary,
            error,
            label: "",
        };
        content.populate(&view, welcome)?;
        window.setFrame_display(placement.resize(window.frame(), frame.size), false);
        window.setContentView(Some(&view));
        if placement.attached {
            window.orderFrontRegardless();
        } else {
            window.orderOut(None);
        }
        content.shown = NSProcessInfo::processInfo().systemUptime();
        Ok(content)
    }

    fn populate(&mut self, view: &NSView, welcome: Option<&str>) -> Result<()> {
        let w = view.bounds().size.width;
        let h = view.bounds().size.height;
        self.button(
            view,
            rect(w - 43.0, h - 42.0, 30.0, 28.0),
            "×",
            "/detach".into(),
        );
        if let Some(request) = self.review.clone() {
            self.details = Some(details(
                view,
                rect(14.0, 58.0, w - 28.0, h - 115.0),
                &request.details,
            )?);
            let mut x = w - 135.0;
            if let Some(title) = request.accept
                && let Some(action) = request.action(true)
            {
                let width = if title == "Allow once" { 120.0 } else { 154.0 };
                x = w - width - 15.0;
                self.button(view, rect(x, 14.0, width, 32.0), title, action);
                x -= 125.0;
            }
            if let Some(action) = request.action(false) {
                let title = if request.kind == Kind::Decision {
                    "Decline"
                } else {
                    "Stop turn"
                };
                self.button(view, rect(x, 14.0, 120.0, 32.0), title, action);
            }
        } else if let Some(error) = &self.error {
            self.details = Some(details(view, rect(14.0, 58.0, w - 28.0, h - 115.0), error)?);
            self.button(
                view,
                rect(w - 135.0, 14.0, 120.0, 32.0),
                "Retry voice",
                "/voice on".into(),
            );
        } else if let Some(web) = self.web.clone() {
            if !matches!(web.as_ref(), Display::Pending) {
                self.button(
                    view,
                    rect(w - 118.0, 10.0, 100.0, 32.0),
                    "Dismiss",
                    "dismiss".into(),
                );
                if !matches!(web.as_ref(), Display::Failed(_)) {
                    self.button(
                        view,
                        rect(w - 228.0, 10.0, 100.0, 32.0),
                        "Sources",
                        "sources".into(),
                    );
                }
            }
        } else if let Some(message) = welcome {
            let notice =
                NSTextField::wrappingLabelWithString(&NSString::from_str(message), view.mtm());
            notice.setFrame(rect(19.0, 10.0, w - 38.0, h - 63.0));
            notice.setFont(Some(&NSFont::systemFontOfSize(12.0)));
            notice.setTextColor(Some(&NSColor::colorWithWhite_alpha(0.86, 1.0)));
            view.addSubview(&notice);
        }
        Ok(())
    }

    fn button(&mut self, view: &NSView, frame: NSRect, title: &str, action: String) {
        let button = NSButton::initWithFrame(NSButton::alloc(view.mtm()), frame);
        button.setTitle(&NSString::from_str(title));
        button.setBezelStyle(NSBezelStyle::Push);
        button.setButtonType(NSButtonType::PushOnPushOff);
        button.setRefusesFirstResponder(true);
        if action == "/detach" {
            button.setBordered(false);
            button.setContentTintColor(Some(&NSColor::lightGrayColor()));
            button.setToolTip(Some(ns_string!("Quit Orbe")));
        }
        view.addSubview(&button);
        self.buttons.push((button, action));
    }

    fn update(&mut self, state: &State, status: &NSStatusBarButton, project: &mut String) {
        if let Some(chosen) = state.project.borrow().as_deref()
            && chosen != project
        {
            chosen.clone_into(project);
            // Draw the title again under the new name.
            self.label = "";
        }
        if let Some(Details { text, hint, .. }) = &self.details {
            hint.setHidden(text.visibleRect().max().y + 1.0 >= text.bounds().max().y);
        }
        let label = state.label();
        let listening = state.voice.get() == Voice::Listening;
        let current_summary = state.summary.borrow().clone();
        let summary_changed = self.summary != current_summary;
        if self.label == label && !summary_changed && !listening {
            return;
        }
        if self.label != label || summary_changed {
            self.label = label;
            self.summary = current_summary;
            status.setTitle(&NSString::from_str(&format!("{label} · {project}")));
            let title = self.review.as_ref().map_or(label, |r| r.title);
            self.title.setStringValue(&NSString::from_str(title));
            let subtitle = subtitle_text(
                project,
                label,
                self.review.is_some(),
                self.web.as_deref().map(Display::label),
                &self.summary,
            );
            let text = NSString::from_str(&subtitle);
            self.subtitle.setStringValue(&text);
            let hint = if state.has_results() {
                format!("{subtitle}\nSay “Lis le prochain résultat en attente.”")
            } else {
                subtitle
            };
            self.subtitle.setToolTip(Some(&NSString::from_str(&hint)));
        }
        let mid = self.title.frame().min().y;
        let mut x = 19.0;
        let mut hue = 0.0;
        for (bar, weight) in self
            .bars
            .iter()
            .zip([0.45, 0.68, 0.87, 1.0, 0.8, 0.62, 0.4])
        {
            let amplitude = if listening {
                state.level.get() * 25.0
            } else {
                10.0
            };
            let height = (amplitude * weight + 4.0).round();
            bar.setFrame(rect(x, mid - height / 2.0, 4.0, height));
            bar.setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.64 + hue,
                0.40,
                0.99 - hue,
                1.0,
            ));
            x += 8.5;
            hue += 0.05;
        }
    }

    // Avoid NSButton's nested mouse-tracking loop. A held click must never
    // stall microphone release, server resolutions or a simultaneous decision.
    fn mouse(&self, event: &NSEvent, window: &NSPanel, placement: &mut Placement) -> bool {
        if placement.track(window, event) {
            return true;
        }
        let down = match event.r#type() {
            NSEventType::LeftMouseDown => true,
            NSEventType::LeftMouseUp => false,
            _ => return false,
        };
        let point = event.locationInWindow();
        let current = down && event.clickCount() == 1 && event.timestamp() >= self.shown;
        let mut handled = false;
        for (button, _) in &self.buttons {
            let inside = contains(button.frame(), point);
            let held = button.isHighlighted();
            handled |= inside || held;
            if down {
                button.highlight(inside && button.isEnabled() && current);
            } else if held {
                button.highlight(false);
                if inside && button.isEnabled() {
                    button.setState(NSControlStateValueOn);
                }
            }
        }
        if down
            && !handled
            && !self
                .details
                .as_ref()
                .is_some_and(|d| contains(d.frame, point))
        {
            if current {
                placement.grab(point, window.frame().size);
            }
            return true;
        }
        handled
    }

    fn take_click(&self, allow_action: bool) -> Option<String> {
        let mut click = None;
        for (button, action) in &self.buttons {
            if button.state() == NSControlStateValueOn {
                if !allow_action && action != "/detach" {
                    continue;
                }
                button.setState(NSControlStateValueOff);
                if button.isEnabled() {
                    if click.is_some() {
                        return None;
                    }
                    click = Some(action.clone());
                }
            }
        }
        if click
            .as_deref()
            .is_some_and(|action| action.starts_with('/'))
        {
            for (button, action) in &self.buttons {
                if action != "/detach" {
                    button.setEnabled(false);
                }
            }
        }
        click
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_review_card_is_not_rebuilt_by_summary_or_web_changes() {
        let state = State::default();
        let review = Rc::new(Review::unconfirmed("req-1"));
        state.review.replace(Some(Rc::clone(&review)));
        let web = Rc::new(Display::Pending);
        assert!(!should_rebuild(
            &state,
            Some(&review),
            None,
            "old summary",
            None,
            Some(&web),
        ));
        assert!(should_rebuild(&state, None, None, "", None, Some(&web),));
    }

    #[test]
    fn subtitle_prefers_review_over_web_and_clamped_size_stays_positive() {
        assert_eq!(
            subtitle_text("Orbe", "Review", true, Some("example.org"), "1 reply ready"),
            "Review · Orbe · 1 reply ready"
        );
        assert_eq!(
            subtitle_text("Orbe", "Ready", false, Some("example.org"), ""),
            "Orbe · example.org"
        );
        assert_eq!(
            clamped_size((520.0, 300.0), NSSize::new(400.0, 250.0)),
            (376.0, 218.0)
        );
        let (w, h) = clamped_size((520.0, 300.0), NSSize::new(10.0, 0.0));
        assert!(w > 0.0 && h > 0.0);
    }
}
