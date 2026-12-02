use std::time::{Duration, Instant};

use super::mounts::WidgetRuntime;
use crate::render::AlternateRenderer;
use crate::{
    FocusId, Frame, InputContext, InputOutcome, KeyBindingResolver, KeyInput, MountOptions,
    Overlay, RenderArea, RenderProgress, TerminalGuard, Theme, TuiRenderer, Widget, WidgetHandle,
    poll_key_input_with_timeout, render_overlay_layers,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderRequest {
    pub revision: u64,
    pub priority: RenderPriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum RenderPriority {
    Background,
    Animation,
    #[default]
    Normal,
    Interactive,
    Immediate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderInvalidator {
    revision: u64,
    requested: bool,
    priority: RenderPriority,
}

impl RenderInvalidator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn request(&mut self) {
        self.request_with_priority(RenderPriority::Normal);
    }

    pub fn request_with_priority(&mut self, priority: RenderPriority) {
        self.revision = self.revision.saturating_add(1);
        self.priority = if self.requested {
            self.priority.max(priority)
        } else {
            priority
        };
        self.requested = true;
    }

    pub fn is_requested(&self) -> bool {
        self.requested
    }

    pub fn take_request(&mut self) -> Option<RenderRequest> {
        if !self.requested {
            self.priority = RenderPriority::Normal;
            return None;
        }
        self.requested = false;
        let priority = self.priority;
        self.priority = RenderPriority::Normal;
        Some(RenderRequest {
            revision: self.revision,
            priority,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderScheduler {
    invalidator: RenderInvalidator,
    last_rendered_revision: u64,
}

impl RenderScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request_render(&mut self) {
        self.invalidator.request();
    }

    pub fn request_render_with_priority(&mut self, priority: RenderPriority) {
        self.invalidator.request_with_priority(priority);
    }

    pub fn is_requested(&self) -> bool {
        self.invalidator.is_requested()
    }

    pub fn next_request(&mut self) -> Option<RenderRequest> {
        let request = self.invalidator.take_request()?;
        (request.revision != self.last_rendered_revision).then_some(request)
    }

    pub fn mark_rendered(&mut self, request: RenderRequest) {
        self.last_rendered_revision = request.revision;
    }

    pub fn priority(&self) -> RenderPriority {
        self.invalidator.priority
    }

    pub fn revision(&self) -> u64 {
        self.invalidator.revision()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    Idle,
    Resize,
    TerminalFocus(bool),
    Key(KeyInput),
}

impl RuntimeEvent {
    pub fn from_key_input(key: KeyInput) -> Self {
        match key {
            KeyInput::None => Self::Idle,
            KeyInput::Resize => Self::Resize,
            KeyInput::FocusGained => Self::TerminalFocus(true),
            KeyInput::FocusLost => Self::TerminalFocus(false),
            key => Self::Key(key),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ComposedFrame {
    pub frame: Frame,
    pub overlays: Vec<crate::OverlayLayer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaintTarget {
    Primary,
    PrimaryNeedsFrame,
    Alternate,
    Unavailable,
}

impl PaintTarget {
    fn is_primary(self) -> bool {
        matches!(self, Self::Primary | Self::PrimaryNeedsFrame)
    }
}

pub struct TuiRuntime<A: 'static> {
    paint_target: PaintTarget,
    alternate: AlternateRenderer,
    widgets: WidgetRuntime<A>,
    bindings: KeyBindingResolver<A>,
    render: RenderScheduler,
    min_render_interval: Duration,
    last_frame_at: Option<Instant>,
    last_terminal_size: Option<(u16, u16)>,
    pending_render: Option<RenderRequest>,
    terminal_focused: bool,
}

impl<A: 'static> Default for TuiRuntime<A> {
    fn default() -> Self {
        Self {
            paint_target: PaintTarget::Primary,
            alternate: AlternateRenderer::default(),
            widgets: WidgetRuntime::default(),
            bindings: KeyBindingResolver::default(),
            render: RenderScheduler::default(),
            min_render_interval: Duration::from_millis(16),
            last_frame_at: None,
            last_terminal_size: None,
            pending_render: None,
            terminal_focused: true,
        }
    }
}

impl<A: 'static> TuiRuntime<A> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mount<C, F>(
        &mut self,
        widget: C,
        options: MountOptions,
        map_action: F,
    ) -> WidgetHandle<C>
    where
        C: Widget + 'static,
        F: FnMut(C::Action) -> A + 'static,
    {
        let handle = self.widgets.mount(widget, options, map_action);
        self.request_render();
        handle
    }

    pub fn mount_widget<C>(&mut self, widget: C, options: MountOptions) -> WidgetHandle<C>
    where
        C: Widget<Action = A> + 'static,
    {
        self.mount(widget, options, |action| action)
    }

    pub fn widget<C: 'static>(&self, handle: WidgetHandle<C>) -> Option<&C> {
        self.widgets.get(handle)
    }

    pub fn update_widget<C: 'static, R>(
        &mut self,
        handle: WidgetHandle<C>,
        update: impl FnOnce(&mut C) -> R,
    ) -> Option<R> {
        let result = self.widgets.update(handle, update);
        if result.is_some() {
            self.request_render();
        }
        result
    }

    pub fn remove_widget<C: 'static>(&mut self, handle: WidgetHandle<C>) -> Option<C> {
        let removed = self.widgets.remove(handle);
        if removed.is_some() {
            self.request_render();
        }
        removed
    }

    pub fn is_widget_visible<C: 'static>(&self, handle: WidgetHandle<C>) -> bool {
        self.widgets.is_visible(handle)
    }

    pub fn show_widget<C: 'static>(&mut self, handle: WidgetHandle<C>) -> bool {
        self.set_widget_visible(handle, true)
    }

    pub fn hide_widget<C: 'static>(&mut self, handle: WidgetHandle<C>) -> bool {
        self.set_widget_visible(handle, false)
    }

    pub fn show_and_focus_widget<C: 'static>(&mut self, handle: WidgetHandle<C>) -> bool {
        let shown = self.show_widget(handle);
        self.focus_widget(handle) || shown
    }

    pub fn set_widget_input_context<C: 'static>(
        &mut self,
        handle: WidgetHandle<C>,
        context: InputContext,
    ) -> bool {
        let changed = self.widgets.set_input_context(handle, context);
        self.request_render_when(changed);
        changed
    }

    pub fn set_widget_visible<C: 'static>(
        &mut self,
        handle: WidgetHandle<C>,
        visible: bool,
    ) -> bool {
        let changed = self.widgets.set_visible(handle, visible);
        self.request_render_when(changed);
        changed
    }

    pub fn focus_widget<C: 'static>(&mut self, handle: WidgetHandle<C>) -> bool {
        let changed = self.widgets.focus(handle);
        self.request_render_when(changed);
        changed
    }

    pub fn unfocus_widget<C: 'static>(&mut self, handle: WidgetHandle<C>) -> bool {
        let changed = self.widgets.unfocus(handle);
        self.request_render_when(changed);
        changed
    }

    pub fn restore_focus(&mut self) -> FocusId {
        let focus = self.widgets.restore_focus();
        self.request_render();
        focus
    }

    pub fn active_focus(&self) -> FocusId {
        self.widgets.active_focus()
    }

    pub fn input_context(&self) -> InputContext {
        self.widgets.input_context()
    }

    pub fn set_key_bindings(&mut self, bindings: KeyBindingResolver<A>) {
        self.bindings = bindings;
    }

    pub fn key_bindings(&self) -> &KeyBindingResolver<A> {
        &self.bindings
    }

    pub fn dispatch_key(&mut self, key: KeyInput) -> InputOutcome<A>
    where
        A: Clone,
    {
        let mut outcome = self.widgets.handle_input(&key);
        if matches!(outcome, InputOutcome::Ignored)
            && let Some(action) = self.bindings.resolve(self.input_context(), &key)
        {
            outcome = InputOutcome::Action(action);
        }
        if outcome.is_consumed() {
            self.request_interactive_render();
        }
        outcome
    }

    pub fn poll_event(&mut self) -> anyhow::Result<RuntimeEvent> {
        self.poll_event_with_timeout(crate::terminal::DEFAULT_POLL_TIMEOUT)
    }

    pub fn poll_event_with_timeout(&mut self, timeout: Duration) -> anyhow::Result<RuntimeEvent> {
        let event = RuntimeEvent::from_key_input(poll_key_input_with_timeout(timeout)?);
        self.accept_event(&event);
        Ok(event)
    }

    pub fn accept_event(&mut self, event: &RuntimeEvent) {
        match event {
            RuntimeEvent::Resize => self.request_immediate_render(),
            RuntimeEvent::TerminalFocus(focused) => {
                self.terminal_focused = *focused;
                self.request_render();
            }
            RuntimeEvent::Idle | RuntimeEvent::Key(_) => {}
        }
    }

    pub fn terminal_focused(&self) -> bool {
        self.terminal_focused
    }

    pub fn terminal_size(&self) -> anyhow::Result<(u16, u16)> {
        Ok(crossterm::terminal::size()?)
    }

    pub fn render_area(&self) -> anyhow::Result<RenderArea> {
        let (width, height) = self.terminal_size()?;
        Ok(RenderArea {
            width: width.saturating_sub(1).max(24),
            height: Some(height as usize),
        })
    }

    pub fn terminal_resized(&mut self) -> anyhow::Result<bool> {
        let size = self.terminal_size()?;
        let resized = self
            .last_terminal_size
            .is_some_and(|previous| previous != size);
        self.last_terminal_size = Some(size);
        if resized {
            self.request_immediate_render();
        }
        Ok(resized)
    }

    pub fn request_render(&mut self) {
        self.render.request_render();
    }

    pub fn request_render_with_priority(&mut self, priority: RenderPriority) {
        self.render.request_render_with_priority(priority);
    }

    pub fn request_interactive_render(&mut self) {
        self.request_render_with_priority(RenderPriority::Interactive);
    }

    pub fn request_immediate_render(&mut self) {
        self.request_render_with_priority(RenderPriority::Immediate);
    }

    pub fn request_render_when(&mut self, condition: bool) {
        if condition {
            self.request_render();
        }
    }

    pub fn render_requested(&self) -> bool {
        self.render.is_requested()
    }

    pub fn set_min_render_interval(&mut self, interval: Duration) {
        self.min_render_interval = interval;
    }

    pub fn render_due(&self) -> bool {
        self.paint_target != PaintTarget::Unavailable
            && self.render_requested()
            && self
                .render_wait_duration()
                .is_none_or(|wait| wait.is_zero())
    }

    pub fn render_wait_duration(&self) -> Option<Duration> {
        if self.paint_target == PaintTarget::Unavailable || !self.render_requested() {
            return None;
        }
        let last_frame_at = self.last_frame_at?;
        self.render_interval_for_priority(self.render.priority())
            .checked_sub(last_frame_at.elapsed())
    }

    fn next_render_request(&mut self) -> Option<RenderRequest> {
        self.render.next_request()
    }

    pub fn render_revision(&self) -> u64 {
        self.render.revision()
    }

    pub fn compose(&self, area: RenderArea, base: &Frame, theme: &Theme) -> ComposedFrame {
        self.compose_owned(area, base.clone(), theme)
    }

    fn compose_owned(&self, area: RenderArea, mut base: Frame, theme: &Theme) -> ComposedFrame {
        let rendered = self.widgets.render(area, theme, base.lines.len());
        base.lines.extend(rendered.frame.lines);
        base.cursor = rendered.frame.cursor.or(base.cursor);
        ComposedFrame {
            frame: base,
            overlays: rendered.overlays,
        }
    }

    pub fn render_widgets(
        &mut self,
        renderer: &mut TuiRenderer,
        theme: &Theme,
    ) -> anyhow::Result<()> {
        let area = self.render_area()?;
        self.render_widgets_in_area(renderer, area, theme)
    }

    pub fn render_widgets_in_area(
        &mut self,
        renderer: &mut TuiRenderer,
        area: RenderArea,
        theme: &Theme,
    ) -> anyhow::Result<()> {
        self.render_frame(renderer, area, &Frame::default(), theme)
    }

    pub fn render_with_base(
        &mut self,
        renderer: &mut TuiRenderer,
        base: &Frame,
        theme: &Theme,
    ) -> anyhow::Result<()> {
        let area = self.render_area()?;
        self.render_frame(renderer, area, base, theme)
    }

    pub fn render_frame(
        &mut self,
        renderer: &mut TuiRenderer,
        area: RenderArea,
        base: &Frame,
        theme: &Theme,
    ) -> anyhow::Result<()> {
        self.render_owned_frame(renderer, area, base.clone(), theme)
    }

    pub fn render_owned_frame(
        &mut self,
        renderer: &mut TuiRenderer,
        area: RenderArea,
        base: Frame,
        theme: &Theme,
    ) -> anyhow::Result<()> {
        self.paint_owned_frame(area, base, theme, |frame, overlays| {
            renderer
                .render_materialized_with_overlays(frame, overlays)
                .map(|()| RenderProgress::Complete)
        })
        .map(|_| ())
    }

    /// Paint once; resume pending history with `continue_render`.
    pub fn render_owned_frame_step(
        &mut self,
        renderer: &mut TuiRenderer,
        area: RenderArea,
        base: Frame,
        theme: &Theme,
    ) -> anyhow::Result<RenderProgress> {
        self.paint_owned_frame(area, base, theme, |frame, overlays| {
            renderer.render_materialized_step(frame, overlays)
        })
    }

    /// Park primary output before entering alternate mode and request its first frame.
    pub fn enter_alternate_screen(
        &mut self,
        terminal: &mut TerminalGuard,
        primary: &mut TuiRenderer,
    ) -> anyhow::Result<()> {
        if self.paint_target.is_primary() {
            primary.park_primary()?;
        }
        self.switch_paint_target(PaintTarget::Alternate, || terminal.enter_alternate_screen())
    }

    /// Restore primary output and request a fresh frame before replay can resume.
    pub fn leave_alternate_screen(&mut self, terminal: &mut TerminalGuard) -> anyhow::Result<()> {
        self.switch_paint_target(PaintTarget::Primary, || terminal.leave_alternate_screen())
    }

    fn switch_paint_target(
        &mut self,
        target: PaintTarget,
        switch: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if self.paint_target == target || (target.is_primary() && self.paint_target.is_primary()) {
            return Ok(());
        }
        anyhow::ensure!(
            self.paint_target != PaintTarget::Unavailable || target.is_primary(),
            "restore the primary screen before entering the alternate screen again"
        );
        // A failed terminal write may already have changed screens.
        self.paint_target = PaintTarget::Unavailable;
        self.alternate = AlternateRenderer::default();
        switch()?;
        self.paint_target = if target.is_primary() {
            PaintTarget::PrimaryNeedsFrame
        } else {
            target
        };
        self.request_immediate_render();
        Ok(())
    }

    /// Compose a viewport frame with mounted widgets and overlays, then paint it
    /// on the alternate screen. Frame and cursor coordinates are viewport-local.
    pub fn render_fullscreen_frame(
        &mut self,
        area: RenderArea,
        frame: Frame,
        theme: &Theme,
    ) -> anyhow::Result<()> {
        self.paint_alternate_frame(|runtime| {
            let size = runtime.terminal_size()?;
            let area = AlternateRenderer::viewport_area(area, size);
            let ComposedFrame { frame, overlays } = runtime.compose_owned(area, frame, theme);
            runtime
                .alternate
                .render(size, area, frame, &overlays, theme)
        })
    }

    fn paint_alternate_frame(
        &mut self,
        paint: impl FnOnce(&mut Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.paint_target == PaintTarget::Alternate,
            "alternate screen is not active"
        );
        let request = self.next_render_request();
        let result = paint(self).map(|()| RenderProgress::Complete);
        self.finish_frame_paint(request, result)?;
        Ok(())
    }

    fn paint_owned_frame(
        &mut self,
        area: RenderArea,
        base: Frame,
        theme: &Theme,
        paint: impl FnOnce(Frame, &[Overlay<'_>]) -> anyhow::Result<RenderProgress>,
    ) -> anyhow::Result<RenderProgress> {
        anyhow::ensure!(
            self.paint_target.is_primary(),
            "primary screen is not active"
        );
        let request = self.next_render_request();
        let ComposedFrame { frame, overlays } = self.compose_owned(area, base, theme);
        let overlays = render_overlay_layers(
            &overlays,
            area.width,
            area.height.unwrap_or(frame.lines.len()),
        );
        self.finish_frame_paint(request, paint(frame, &overlays))
    }

    fn finish_frame_paint(
        &mut self,
        request: Option<RenderRequest>,
        result: anyhow::Result<RenderProgress>,
    ) -> anyhow::Result<RenderProgress> {
        // A replay-only flush does not create a new frame or restart its deadline.
        if result.is_ok() {
            self.last_frame_at = Some(Instant::now());
            if self.paint_target == PaintTarget::PrimaryNeedsFrame {
                self.paint_target = PaintTarget::Primary;
            }
        }
        if self.paint_target == PaintTarget::Alternate {
            self.acknowledge_render(request, result)
        } else {
            self.finish_render_step(request, result)
        }
    }

    /// Whether primary history replay is pending on the active screen.
    pub fn render_pending(&self) -> bool {
        self.paint_target == PaintTarget::Primary && self.pending_render.is_some()
    }

    /// Advance history; resize requests a fresh frame.
    pub fn continue_render(
        &mut self,
        renderer: &mut TuiRenderer,
    ) -> anyhow::Result<RenderProgress> {
        anyhow::ensure!(
            self.render_pending(),
            "primary history replay is not active"
        );
        let result = renderer.continue_render().map(|progress| {
            progress.unwrap_or_else(|| {
                self.request_immediate_render();
                RenderProgress::Pending
            })
        });
        self.finish_render_step(None, result)
    }

    fn finish_render_step(
        &mut self,
        request: Option<RenderRequest>,
        result: anyhow::Result<RenderProgress>,
    ) -> anyhow::Result<RenderProgress> {
        let request = match (request, self.pending_render.take()) {
            (Some(current), Some(pending)) => RenderRequest {
                priority: current.priority.max(pending.priority),
                ..current
            },
            (Some(request), None) | (None, Some(request)) => request,
            (None, None) => RenderRequest {
                revision: self.render.revision(),
                priority: RenderPriority::Normal,
            },
        };
        if matches!(result, Ok(RenderProgress::Pending)) {
            self.pending_render = Some(request);
        }
        self.acknowledge_render(Some(request), result)
    }

    fn acknowledge_render(
        &mut self,
        request: Option<RenderRequest>,
        result: anyhow::Result<RenderProgress>,
    ) -> anyhow::Result<RenderProgress> {
        match &result {
            Ok(RenderProgress::Complete) => {
                if let Some(request) = request {
                    self.render.mark_rendered(request);
                }
            }
            Ok(RenderProgress::Pending) => {}
            Err(_) => self.request_render_with_priority(
                request.map_or(RenderPriority::Normal, |r| r.priority),
            ),
        }
        result
    }

    pub fn render_if_requested(
        &mut self,
        renderer: &mut TuiRenderer,
        base: &Frame,
        theme: &Theme,
    ) -> anyhow::Result<bool> {
        if !self.render_due() {
            return Ok(false);
        }
        self.render_with_base(renderer, base, theme)?;
        Ok(true)
    }

    fn render_interval_for_priority(&self, priority: RenderPriority) -> Duration {
        match priority {
            RenderPriority::Immediate | RenderPriority::Interactive => Duration::ZERO,
            RenderPriority::Normal => self.min_render_interval,
            RenderPriority::Animation | RenderPriority::Background => self.min_render_interval * 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CursorPosition, StyledLine, ThemeColor};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Action {
        Submit,
    }

    struct TestWidget {
        outcome: InputOutcome<&'static str>,
    }

    impl Widget for TestWidget {
        type Action = &'static str;

        fn render(&self, context: &crate::RenderContext<'_>) -> Vec<StyledLine> {
            let area = context.area;
            vec![StyledLine::new("test", ThemeColor::Default).fit(area.width)]
        }

        fn handle_input(&mut self, _key: &KeyInput) -> InputOutcome<Self::Action> {
            self.outcome.clone()
        }

        fn cursor(&self, _area: RenderArea) -> Option<CursorPosition> {
            Some(CursorPosition { row: 0, col: 0 })
        }
    }

    fn focused_options(context: InputContext) -> MountOptions {
        MountOptions::after_root(context).focusable()
    }

    #[test]
    fn external_events_preserve_focus_resize_and_input_scheduling() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.set_min_render_interval(Duration::from_secs(60));
        runtime.accept_event(&RuntimeEvent::TerminalFocus(false));
        assert!(!runtime.terminal_focused());
        let request = runtime.next_render_request().unwrap();
        runtime
            .finish_frame_paint(Some(request), Ok(RenderProgress::Complete))
            .unwrap();

        runtime.accept_event(&RuntimeEvent::TerminalFocus(true));
        assert!(runtime.terminal_focused());
        assert!(runtime.render_requested());
        assert!(!runtime.render_due());

        runtime.accept_event(&RuntimeEvent::Resize);
        assert!(runtime.render_due());
        let request = runtime.next_render_request().unwrap();
        runtime
            .finish_frame_paint(Some(request), Ok(RenderProgress::Complete))
            .unwrap();

        runtime.accept_event(&RuntimeEvent::Key(KeyInput::Char('x')));
        assert!(!runtime.render_requested());
        runtime.accept_event(&RuntimeEvent::Idle);
        assert!(!runtime.render_requested());
    }

    #[test]
    fn maps_widget_actions_and_requests_render() {
        let mut runtime = TuiRuntime::<Action>::new();
        let handle = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Action("submit"),
            },
            focused_options(InputContext::Editor),
            |_| Action::Submit,
        );
        runtime.focus_widget(handle);

        assert_eq!(
            runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(Action::Submit)
        );
        assert!(runtime.render_requested());
        assert_eq!(runtime.input_context(), InputContext::Editor);
    }

    #[test]
    fn focus_restores_visible_widgets_but_not_hidden_history() {
        let mut runtime = TuiRuntime::<Action>::new();
        let first = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            focused_options(InputContext::Editor),
            |_| Action::Submit,
        );
        let second = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            focused_options(InputContext::Picker),
            |_| Action::Submit,
        );

        runtime.focus_widget(first);
        runtime.focus_widget(second);
        runtime.set_widget_visible(second, false);

        assert_eq!(runtime.active_focus(), first.id());
        runtime.set_widget_visible(first, false);

        assert_eq!(runtime.active_focus(), FocusId::ROOT);
        assert_eq!(runtime.input_context(), InputContext::Global);
    }

    #[test]
    fn updates_focused_widget_input_context() {
        let mut runtime = TuiRuntime::<Action>::new();
        let handle = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions::input(InputContext::Editor).focused(),
            |_| Action::Submit,
        );

        assert!(runtime.set_widget_input_context(handle, InputContext::Picker));
        assert_eq!(runtime.input_context(), InputContext::Picker);
        assert!(runtime.render_requested());
    }

    #[test]
    fn update_requests_render() {
        let mut runtime = TuiRuntime::<Action>::new();
        let handle = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions::default(),
            |_| Action::Submit,
        );
        let request = runtime.next_render_request().expect("mount render request");
        runtime
            .finish_frame_paint(Some(request), Ok(RenderProgress::Complete))
            .unwrap();

        runtime.update_widget(handle, |_| {});

        assert!(runtime.render_requested());
    }

    #[test]
    fn input_preempts_background_render_without_timer_wait() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.set_min_render_interval(Duration::from_secs(60));
        runtime.mount(
            TestWidget {
                outcome: InputOutcome::Consumed,
            },
            MountOptions::input(InputContext::Editor).focused(),
            |_| Action::Submit,
        );
        let request = runtime.next_render_request().unwrap();
        runtime
            .finish_frame_paint(Some(request), Ok(RenderProgress::Complete))
            .unwrap();
        runtime.request_render_with_priority(RenderPriority::Background);
        assert!(!runtime.render_due());

        assert!(runtime.dispatch_key(KeyInput::Char('x')).is_consumed());

        assert!(runtime.render_due());
        assert_eq!(runtime.render_wait_duration(), None);
        let request = runtime.next_render_request().unwrap();
        runtime
            .finish_render_step(Some(request), Err(anyhow::anyhow!("paint failed")))
            .unwrap_err();
        assert!(runtime.render_due());
    }

    #[test]
    fn replay_batches_do_not_restart_the_frame_deadline() {
        let mut runtime = TuiRuntime::<Action>::new();
        let interval = Duration::from_secs(60);
        runtime.set_min_render_interval(interval);
        runtime.request_render();
        let request = runtime.next_render_request();
        runtime
            .finish_frame_paint(request, Ok(RenderProgress::Pending))
            .unwrap();
        runtime.request_render_with_priority(RenderPriority::Background);
        runtime.last_frame_at = Some(Instant::now() - interval);
        assert!(!runtime.render_due());

        let frame_time = Instant::now() - interval * 2;
        runtime.last_frame_at = Some(frame_time);
        for progress in [RenderProgress::Pending, RenderProgress::Complete] {
            runtime.finish_render_step(None, Ok(progress)).unwrap();
            assert_eq!(runtime.last_frame_at, Some(frame_time));
            assert!(runtime.render_requested());
            assert!(runtime.render_due());
        }
    }

    #[test]
    fn alternate_paint_preserves_pending_primary_replay() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.set_min_render_interval(Duration::from_secs(60));
        runtime.request_interactive_render();
        let primary = runtime.next_render_request().unwrap();
        runtime
            .finish_frame_paint(Some(primary), Ok(RenderProgress::Pending))
            .unwrap();

        let prior_frame = Instant::now() - Duration::from_secs(120);
        runtime.last_frame_at = Some(prior_frame);
        runtime
            .render_fullscreen_frame(RenderArea::width(80), Frame::default(), &Theme::default())
            .unwrap_err();
        runtime
            .switch_paint_target(PaintTarget::Alternate, || Ok(()))
            .unwrap();
        assert!(runtime.render_due());
        assert!(!runtime.render_pending());
        assert!(
            runtime
                .continue_render(&mut TuiRenderer::default())
                .is_err()
        );
        let area = RenderArea {
            width: 80,
            height: Some(24),
        };
        runtime
            .paint_owned_frame(area, Frame::default(), &Theme::default(), |_, _| {
                panic!("primary painted while inactive")
            })
            .unwrap_err();
        let alternate = runtime.render_revision();
        runtime.paint_alternate_frame(|_| Ok(())).unwrap();
        assert!(runtime.last_frame_at.is_some_and(|time| time > prior_frame));
        assert_eq!(runtime.pending_render, Some(primary));
        assert_eq!(runtime.render.last_rendered_revision, alternate);
        assert!(!runtime.render_requested());

        runtime.request_render_with_priority(RenderPriority::Background);
        assert!(!runtime.render_due());
        let frame_time = runtime.last_frame_at;
        runtime
            .paint_alternate_frame(|_| Err(anyhow::anyhow!("alternate output failed")))
            .unwrap_err();
        assert_eq!(runtime.pending_render, Some(primary));
        assert_eq!(runtime.last_frame_at, frame_time);
        assert_eq!(runtime.render.last_rendered_revision, alternate);
        assert_eq!(runtime.render.priority(), RenderPriority::Background);
        assert!(runtime.render_requested());
        assert!(!runtime.render_due());

        runtime
            .switch_paint_target(PaintTarget::Primary, || Ok(()))
            .unwrap();
        assert!(runtime.render_due());
        assert!(!runtime.render_pending());
        assert!(
            runtime
                .continue_render(&mut TuiRenderer::default())
                .is_err()
        );
        let closing = runtime.next_render_request().unwrap();
        runtime
            .finish_frame_paint(Some(closing), Ok(RenderProgress::Pending))
            .unwrap();
        assert!(runtime.render_pending());
        assert_eq!(runtime.pending_render, Some(closing));
        assert_eq!(runtime.render.last_rendered_revision, alternate);
        let frame_time = runtime.last_frame_at;
        runtime
            .finish_render_step(None, Ok(RenderProgress::Complete))
            .unwrap();
        assert!(!runtime.render_pending());
        assert_eq!(runtime.render.last_rendered_revision, closing.revision);
        assert_eq!(runtime.last_frame_at, frame_time);
    }

    #[test]
    fn failed_switch_blocks_paint_until_primary_is_restored() {
        for from in [PaintTarget::Primary, PaintTarget::Alternate] {
            let mut runtime = TuiRuntime::<Action>::new();
            runtime.switch_paint_target(from, || Ok(())).unwrap();
            runtime.request_immediate_render();
            let to = if from.is_primary() {
                PaintTarget::Alternate
            } else {
                PaintTarget::Primary
            };
            runtime
                .switch_paint_target(to, || anyhow::bail!("terminal output failed"))
                .unwrap_err();
            assert!(!runtime.render_due());
            runtime
                .paint_alternate_frame(|_| panic!("screen is unknown"))
                .unwrap_err();
            runtime
                .switch_paint_target(PaintTarget::Alternate, || {
                    panic!("must restore primary first")
                })
                .unwrap_err();
            runtime
                .switch_paint_target(PaintTarget::Primary, || Ok(()))
                .unwrap();
            assert!(runtime.render_due());
        }
    }

    #[test]
    fn pending_paint_keeps_completion_unacknowledged_and_failure_retryable() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.request_interactive_render();
        let request = runtime.next_render_request().unwrap();
        assert_eq!(
            runtime
                .finish_render_step(Some(request), Ok(RenderProgress::Pending))
                .unwrap(),
            RenderProgress::Pending
        );
        assert!(runtime.render_pending());
        assert_ne!(runtime.render.last_rendered_revision, request.revision);
        runtime.request_render_with_priority(RenderPriority::Background);
        let later = runtime.next_render_request().unwrap();
        assert_eq!(later.priority, RenderPriority::Background);
        runtime
            .finish_frame_paint(Some(later), Ok(RenderProgress::Pending))
            .unwrap();
        assert_ne!(runtime.render.last_rendered_revision, later.revision);
        assert!(
            runtime
                .finish_render_step(None, Err(anyhow::anyhow!("output failed")))
                .is_err()
        );
        assert!(!runtime.render_pending());
        assert!(runtime.render_due());
        let retry = runtime.next_render_request().unwrap();
        assert_eq!(retry.priority, RenderPriority::Interactive);
        runtime
            .finish_render_step(Some(retry), Ok(RenderProgress::Complete))
            .unwrap();
        assert_eq!(runtime.render.last_rendered_revision, retry.revision);
        assert!(!runtime.render_pending());
    }

    #[test]
    fn preserves_base_cursor_when_input_only_widget_owns_focus() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions::input(InputContext::Editor).focused(),
            |_| Action::Submit,
        );
        let base = Frame {
            lines: vec![StyledLine::new("root", ThemeColor::Default)],
            cursor: Some(crate::Cursor { row: 0, col: 2 }),
            ..Frame::default()
        };

        let composed = runtime.compose(RenderArea::width(20), &base, &Theme::default());

        assert_eq!(composed.frame.cursor, base.cursor);
    }

    #[test]
    fn composes_headlessly_over_an_explicit_root_frame() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions::default(),
            |_| Action::Submit,
        );
        let base = Frame {
            lines: vec![StyledLine::new("root", ThemeColor::Default)],
            cursor: None,
            ..Frame::default()
        };

        let composed = runtime.compose(
            RenderArea {
                width: 20,
                height: Some(10),
            },
            &base,
            &Theme::default(),
        );

        assert_eq!(
            composed
                .frame
                .lines
                .iter()
                .map(|line| line.text.trim())
                .collect::<Vec<_>>(),
            vec!["root", "test"]
        );
        assert!(composed.overlays.is_empty());
    }

    #[test]
    fn nested_overlay_show_and_focus_policy_is_explicit() {
        let mut runtime = TuiRuntime::<Action>::new();
        let first = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions::overlay(
                InputContext::Overlay,
                crate::OverlayOptions::centered_panel(),
            ),
            |_| Action::Submit,
        );
        let second = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions::overlay(
                InputContext::Dialog,
                crate::OverlayOptions::centered_panel(),
            ),
            |_| Action::Submit,
        );

        runtime.hide_widget(second);
        assert_eq!(runtime.active_focus(), first.id());
        runtime.show_widget(second);
        assert_eq!(runtime.active_focus(), first.id());
        assert!(runtime.show_and_focus_widget(second));
        assert_eq!(runtime.active_focus(), second.id());
        assert_eq!(runtime.dispatch_key(KeyInput::Esc), InputOutcome::Consumed);
    }

    #[test]
    fn capturing_widget_blocks_fallback_bindings() {
        let mut runtime = TuiRuntime::<Action>::new();
        runtime.set_key_bindings(KeyBindingResolver::new().bind(
            InputContext::Global,
            KeyInput::Esc,
            Action::Submit,
        ));
        let handle = runtime.mount(
            TestWidget {
                outcome: InputOutcome::Ignored,
            },
            MountOptions {
                capture_input: true,
                ..focused_options(InputContext::Overlay)
            },
            |_| Action::Submit,
        );
        runtime.focus_widget(handle);

        assert_eq!(runtime.dispatch_key(KeyInput::Esc), InputOutcome::Consumed);
    }
}
