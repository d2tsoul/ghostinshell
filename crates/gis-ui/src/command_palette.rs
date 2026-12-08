//! The command palette: the catalog's actions, filtered as the query is
//! typed, and the one chosen run with the text it asks for.

use std::ops::Range;

use gis_config::Theme;
use gis_core::actions::{ActionSpec, ArgKind, ArgSpec, CATALOG};
use gpui_kit::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle,
    IntoElement, KeyDownEvent, MouseDownEvent, Pixels, Point, Render, SharedString, UTF16Selection,
    WeakFocusHandle, Window, canvas, div, prelude::*, px,
};
use serde_json::{Map, Value};

use crate::terminal_element::hsla;

/// The palette's key context, where the app's window binds nothing to the
/// keys gpui-base's `Root` binds.
pub(crate) const KEY_CONTEXT: &str = "CommandPalette";

/// The most characters the query and the text each hold. *First value.*
pub const TEXT_LIMIT: usize = 256;

/// The most rows drawn at once; the arrows scroll the rest into view.
/// *First value.*
const ROWS_SHOWN: usize = 10;

/// What the palette ends with. Before it emits either, focus is back on the
/// view that had it when the palette opened.
#[derive(Debug, Clone, PartialEq)]
pub enum PaletteEvent {
    /// Run `action` with `args`.
    Run {
        action: &'static ActionSpec,
        args: Map<String, Value>,
    },
    /// Closed with nothing run.
    Dismissed,
}

enum Step {
    /// The query filters the rows.
    Query,
    /// The text is the value of `action.args[asked]`, a required argument;
    /// those before it are in `args`.
    Text {
        action: &'static ActionSpec,
        asked: usize,
        args: Map<String, Value>,
    },
}

pub struct CommandPalette {
    step: Step,
    /// The query, or at the text step the text.
    input: String,
    /// Text the input method is composing: drawn, and part of nothing yet.
    marked: String,
    /// `input` and `marked` as drawn, remade when either changes.
    shown: (SharedString, SharedString),
    /// The actions the query lists, in catalog order.
    rows: Vec<&'static ActionSpec>,
    selected: usize,
    /// The first row drawn.
    first: usize,
    theme: Theme,
    focus: FocusHandle,
    /// Whether the palette has taken focus, which it does on its first draw.
    took_focus: bool,
    /// The view that had focus when the palette took it.
    back: Option<WeakFocusHandle>,
}

impl EventEmitter<PaletteEvent> for CommandPalette {}

impl CommandPalette {
    pub fn new(theme: Theme, cx: &mut Context<Self>) -> CommandPalette {
        let mut palette = CommandPalette {
            step: Step::Query,
            input: String::new(),
            marked: String::new(),
            shown: Default::default(),
            rows: Vec::with_capacity(CATALOG.len()),
            selected: 0,
            first: 0,
            theme,
            focus: cx.focus_handle(),
            took_focus: false,
            back: None,
        };
        palette.filter();
        palette
    }

    /// The actions listed, in catalog order.
    pub fn rows(&self) -> &[&'static ActionSpec] {
        &self.rows
    }

    pub fn selected(&self) -> Option<&'static ActionSpec> {
        self.rows.get(self.selected).copied()
    }

    /// The query, or at the text step the text.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// The argument the text step asks for, if the palette is at it.
    pub fn asked(&self) -> Option<&'static ArgSpec> {
        match &self.step {
            Step::Query => None,
            Step::Text { action, asked, .. } => Some(&action.args[*asked]),
        }
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Refills the rows from the query: an action whose required arguments
    /// are all text, each word of the query in its title or name, case
    /// ignored.
    fn filter(&mut self) {
        self.rows.clear();
        let words = || self.input.split_whitespace();
        self.rows.extend(CATALOG.iter().filter(|action| {
            listed(action)
                && words().all(|word| contains(action.title, word) || contains(action.name, word))
        }));
        self.selected = 0;
        self.first = 0;
    }

    fn input_changed(&mut self, cx: &mut Context<Self>) {
        if let Step::Query = self.step {
            self.filter();
        }
        self.shown.0 = SharedString::from(self.input.clone());
        cx.notify();
    }

    fn marked_changed(&mut self, cx: &mut Context<Self>) {
        self.shown.1 = SharedString::from(self.marked.clone());
        cx.notify();
    }

    fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let room = TEXT_LIMIT.saturating_sub(self.input.chars().count());
        self.input.extend(text.chars().take(room));
        self.input_changed(cx);
    }

    fn select(&mut self, down: bool, cx: &mut Context<Self>) {
        let last = self.rows.len().saturating_sub(1);
        self.selected = if down {
            (self.selected + 1).min(last)
        } else {
            self.selected.saturating_sub(1)
        };
        if self.selected < self.first {
            self.first = self.selected;
        } else if self.selected >= self.first + ROWS_SHOWN {
            self.first = self.selected + 1 - ROWS_SHOWN;
        }
        cx.notify();
    }

    /// Return: runs the selected action, or asks for its first required
    /// argument; at the text step takes the text, unless it is blank, and
    /// asks for the next or runs.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (action, args, from) = match &mut self.step {
            Step::Query => match self.rows.get(self.selected) {
                Some(action) => (*action, Map::new(), 0),
                None => return,
            },
            Step::Text {
                action,
                asked,
                args,
            } => {
                if self.input.trim().is_empty() {
                    return;
                }
                let name = action.args[*asked].name;
                args.insert(name.to_owned(), Value::String(self.input.clone()));
                (*action, std::mem::take(args), *asked + 1)
            }
        };
        let next = action.args.iter().enumerate().skip(from);
        match next
            .filter(|(_, arg)| arg.required)
            .map(|(at, _)| at)
            .next()
        {
            Some(asked) => {
                self.step = Step::Text {
                    action,
                    asked,
                    args,
                };
                self.input.clear();
                self.input_changed(cx);
            }
            None => self.close(PaletteEvent::Run { action, args }, window, cx),
        }
    }

    /// Gives focus back to the view that had it, if it is still there, and
    /// emits `event`.
    fn close(&mut self, event: PaletteEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(back) = self.back.as_ref().and_then(WeakFocusHandle::upgrade) {
            window.focus(&back, cx);
        }
        cx.emit(event);
    }

    /// Takes the palette's keys and stops each one it takes. Tab and
    /// shift-tab do nothing. While text is marked every other key is the
    /// input method's.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if key == "tab" {
            cx.stop_propagation();
            return;
        }
        if !self.marked.is_empty() {
            return;
        }
        match key {
            "enter" => self.confirm(window, cx),
            "escape" => self.close(PaletteEvent::Dismissed, window, cx),
            "up" | "down" if matches!(self.step, Step::Query) => self.select(key == "down", cx),
            "backspace" => {
                if self.input.pop().is_some() {
                    self.input_changed(cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn row(&self, action: &'static ActionSpec, selected: bool) -> impl IntoElement {
        let theme = &self.theme;
        div()
            .flex()
            .gap_2()
            .px_2()
            .when(selected, |row| row.bg(hsla(theme.sidebar_selected)))
            .child(div().flex_1().child(SharedString::new_static(action.title)))
            .child(
                div()
                    .opacity(0.6)
                    .child(SharedString::new_static(action.name)),
            )
            .when_some(action.key, |row, key| {
                row.child(div().opacity(0.6).child(SharedString::new_static(key)))
            })
    }
}

/// Whether the palette lists `action`: every argument it requires is text,
/// which the palette asks for.
fn listed(action: &ActionSpec) -> bool {
    action
        .args
        .iter()
        .all(|arg| !arg.required || arg.kind == ArgKind::Text)
}

/// Whether `word` is in `text`, ASCII case ignored.
fn contains(text: &str, word: &str) -> bool {
    text.as_bytes()
        .windows(word.len())
        .any(|window| window.eq_ignore_ascii_case(word.as_bytes()))
}

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.took_focus {
            self.took_focus = true;
            self.back = window.focused(cx).map(|focused| focused.downgrade());
            window.focus(&self.focus, cx);
        }
        let theme = &self.theme;
        let focus = self.focus.clone();
        let palette = cx.entity();
        let input = div()
            .relative()
            .flex()
            .min_h(px(20.))
            .overflow_hidden()
            .px_2()
            .border_b_1()
            .border_color(hsla(theme.pane_border))
            .child(self.shown.0.clone())
            .child(div().underline().child(self.shown.1.clone()))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, palette), cx)
                    },
                )
                .absolute()
                .size_full(),
            );
        let body = match &self.step {
            Step::Query => div().children(
                self.rows
                    .iter()
                    .enumerate()
                    .skip(self.first)
                    .take(ROWS_SHOWN)
                    .map(|(at, action)| self.row(action, at == self.selected)),
            ),
            Step::Text { action, asked, .. } => div()
                .px_2()
                .child(SharedString::new_static(action.title))
                .child(
                    div()
                        .opacity(0.6)
                        .child(SharedString::new_static(action.args[*asked].help)),
                ),
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .on_any_mouse_down(cx.listener(|palette, _: &MouseDownEvent, window, cx| {
                palette.close(PaletteEvent::Dismissed, window, cx)
            }))
            .flex()
            .flex_col()
            .items_center()
            .pt(px(48.))
            .child(
                div()
                    .key_context(KEY_CONTEXT)
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::key_down))
                    .w(px(480.))
                    .max_w_full()
                    .occlude()
                    .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                    .bg(hsla(theme.sidebar_background))
                    .text_color(hsla(theme.sidebar_text))
                    .border_1()
                    .border_color(hsla(theme.pane_border))
                    .child(input)
                    .child(body),
            )
    }
}

/// The palette's text, for the input method, is the input then the marked
/// text, its caret at the end. Ranges count UTF-16 code units. Text the
/// input method commits is added at the end, whatever range it names.
impl EntityInputHandler for CommandPalette {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<u16> = self
            .input
            .encode_utf16()
            .chain(self.marked.encode_utf16())
            .collect();
        let range = range.start.min(units.len())..range.end.min(units.len());
        *adjusted = Some(range.clone());
        Some(String::from_utf16_lossy(units.get(range)?))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.input.encode_utf16().count() + self.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let start = self.input.encode_utf16().count();
        (!self.marked.is_empty()).then(|| start..start + self.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let marked = std::mem::take(&mut self.marked);
        self.marked_changed(cx);
        self.type_text(&marked, cx);
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked.clear();
        self.marked_changed(cx);
        self.type_text(text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked.clear();
        self.marked.extend(text.chars().take(TEXT_LIMIT));
        self.marked_changed(cx);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use gis_config::{Config, Theme};
    use gis_core::actions::{CATALOG, find};
    use gpui_kit::test::TestInput;
    use gpui_kit::{
        AnyWindowHandle, AppContext, Bounds, Context, ElementInputHandler, Entity, FocusHandle,
        IntoElement, Keystroke, Modifiers, MouseButton, MouseDownEvent, PlatformInput, Render,
        TestAppContext, Window, div, point, prelude::*, px,
    };
    use serde_json::json;

    use super::{CommandPalette, PaletteEvent, TEXT_LIMIT};
    use crate::startup::open_app_window;
    use crate::terminal_view::tests::{draw, window_size};

    /// A view holding the palette, as `RootView` does: it drops the palette
    /// on either event, and keeps each event. Before the palette it has
    /// focus, on an element that is a tab stop.
    struct Host {
        palette: Option<Entity<CommandPalette>>,
        events: Vec<PaletteEvent>,
        before: Option<FocusHandle>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .relative()
                .size_full()
                .children(self.before.as_ref().map(|before| {
                    div()
                        .size_full()
                        .track_focus(&before.clone().tab_stop(true))
                }))
                .children(self.palette.clone())
        }
    }

    /// A window from `open_app_window`, 80 by 24 cells, its `Host` focused
    /// and holding a palette, drawn once.
    fn host(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Host>) {
        let size = window_size(80, 24, cx);
        let opening = cx.update(|cx| {
            open_app_window(Some(size), &Config::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let before = cx.focus_handle();
                    window.focus(&before, cx);
                    Host {
                        palette: None,
                        events: Vec::new(),
                        before: Some(before),
                    }
                })
            })
        });
        let (window, host) = cx.foreground_executor().block_test(opening).unwrap();
        draw(window, cx);
        open(window, &host, cx);
        (window, host)
    }

    fn open(window: AnyWindowHandle, host: &Entity<Host>, cx: &mut TestAppContext) {
        host.update(cx, |host, cx| {
            let palette = cx.new(|cx| CommandPalette::new(Theme::twilight(), cx));
            cx.subscribe(&palette, |host, _, event: &PaletteEvent, cx| {
                host.palette = None;
                host.events.push(event.clone());
                cx.notify();
            })
            .detach();
            host.palette = Some(palette);
        });
        draw(window, cx);
    }

    fn palette(host: &Entity<Host>, cx: &TestAppContext) -> Entity<CommandPalette> {
        host.read_with(cx, |host, _| host.palette.clone().unwrap())
    }

    fn names(host: &Entity<Host>, cx: &TestAppContext) -> Vec<&'static str> {
        palette(host, cx).read_with(cx, |palette, _| {
            palette.rows().iter().map(|action| action.name).collect()
        })
    }

    fn events(host: &Entity<Host>, cx: &TestAppContext) -> Vec<PaletteEvent> {
        host.read_with(cx, |host, _| host.events.clone())
    }

    fn run(name: &str, args: serde_json::Value) -> PaletteEvent {
        let serde_json::Value::Object(args) = args else {
            panic!("args are an object")
        };
        PaletteEvent::Run {
            action: find(name).unwrap(),
            args,
        }
    }

    /// Which of the host's two focus handles has focus: the palette's, the
    /// one before it, or neither.
    fn focused(
        window: AnyWindowHandle,
        host: &Entity<Host>,
        cx: &mut TestAppContext,
    ) -> &'static str {
        cx.update_window(window, |_, window, cx| {
            let focused = window.focused(cx);
            let host = host.read(cx);
            if focused.is_none() {
                "nothing"
            } else if focused.as_ref() == host.before.as_ref() {
                "before"
            } else if host
                .palette
                .as_ref()
                .map(|palette| palette.read(cx).focus_handle())
                == focused.as_ref()
            {
                "palette"
            } else {
                "other"
            }
        })
        .unwrap()
    }

    /// Presses `button` at `x`, `y` in the window.
    pub(crate) fn mouse_down(window: AnyWindowHandle, x: f32, y: f32, cx: &mut TestAppContext) {
        let event = MouseDownEvent {
            button: MouseButton::Left,
            position: point(px(x), px(y)),
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        };
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(PlatformInput::MouseDown(event), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// Runs `input` on a `TestInput` for the palette, as the input method
    /// does.
    fn input_method(
        window: AnyWindowHandle,
        host: &Entity<Host>,
        cx: &mut TestAppContext,
        input: impl FnOnce(&mut TestInput, &mut gpui_kit::App),
    ) {
        let palette = palette(host, cx);
        cx.update_window(window, |_, window, cx| {
            let bounds = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
            input(
                &mut TestInput::new(ElementInputHandler::new(bounds, palette), window),
                cx,
            );
        })
        .unwrap();
        draw(window, cx);
    }

    #[gpui_kit::test]
    fn criterion_1_the_empty_query_lists_every_action_without_an_id_to_ask(
        cx: &mut TestAppContext,
    ) {
        let (window, host) = host(cx);
        assert_eq!(focused(window, &host, cx), "palette");
        let rows: Vec<_> = palette(&host, cx).read_with(cx, |palette, _| {
            palette
                .rows()
                .iter()
                .map(|action| (action.title, action.name, action.key))
                .collect()
        });
        let expected: Vec<_> = CATALOG
            .iter()
            .filter(|action| {
                !["workspace.select", "pane.focus", "tab.select"].contains(&action.name)
            })
            .map(|action| (action.title, action.name, action.key))
            .collect();
        assert_eq!(rows, expected);
        assert_eq!(rows.len(), CATALOG.len() - 3);
        let zoom = rows.iter().find(|(_, name, _)| *name == "pane.zoom");
        assert_eq!(zoom.unwrap().2, Some("cmd+k z"));
        draw(window, cx);
    }

    #[gpui_kit::test]
    fn criterion_2_each_word_filters_by_title_or_name_case_ignored(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        cx.simulate_input(window, "pane.split");
        assert_eq!(names(&host, cx), ["pane.split-right", "pane.split-down"]);
        let selected = palette(&host, cx).read_with(cx, |palette, _| palette.selected());
        assert_eq!(selected.map(|action| action.name), Some("pane.split-right"));

        cx.simulate_keystrokes(window, &["backspace"; 12].join(" "));
        assert_eq!(names(&host, cx).len(), CATALOG.len() - 3);
        cx.simulate_input(window, "PANE.SPLIT down");
        assert_eq!(names(&host, cx), ["pane.split-down"]);

        cx.simulate_keystrokes(window, &["backspace"; 20].join(" "));
        cx.simulate_input(window, "zzz");
        assert_eq!(names(&host, cx), Vec::<&str>::new());
        cx.simulate_keystrokes(window, "down up enter");
        assert_eq!(events(&host, cx), []);
        assert_eq!(focused(window, &host, cx), "palette");
    }

    #[gpui_kit::test]
    fn criterion_3_the_arrows_stop_at_the_ends(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        cx.simulate_input(window, "pane.split");
        cx.simulate_keystrokes(window, "down down enter");
        assert_eq!(events(&host, cx), [run("pane.split-down", json!({}))]);
        assert_eq!(focused(window, &host, cx), "before");

        open(window, &host, cx);
        cx.simulate_input(window, "pane.split");
        cx.simulate_keystrokes(window, "up enter");
        assert_eq!(events(&host, cx)[1], run("pane.split-right", json!({})));
    }

    #[gpui_kit::test]
    fn criterion_4_an_action_that_needs_text_asks_for_it(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        cx.simulate_input(window, "rename");
        cx.simulate_keystrokes(window, "enter");
        let asked = palette(&host, cx).read_with(cx, |palette, _| palette.asked());
        assert_eq!(asked.map(|arg| arg.name), Some("title"));
        cx.simulate_keystrokes(
            window,
            "enter space space enter backspace backspace backspace",
        );
        assert_eq!(events(&host, cx), []);
        cx.simulate_input(window, "api");
        cx.simulate_keystrokes(window, "enter");
        assert_eq!(
            events(&host, cx),
            [run("workspace.rename", json!({"title": "api"}))]
        );

        open(window, &host, cx);
        let long = "x".repeat(300);
        input_method(window, &host, cx, |input, cx| input.commit_text(&long, cx));
        let query = palette(&host, cx).read_with(cx, |palette, _| palette.input().len());
        assert_eq!(query, TEXT_LIMIT);
        cx.simulate_keystrokes(window, &["backspace"; TEXT_LIMIT].join(" "));
        cx.simulate_input(window, "rename");
        cx.simulate_keystrokes(window, "enter");
        input_method(window, &host, cx, |input, cx| input.commit_text(&long, cx));
        input_method(window, &host, cx, |input, cx| input.commit_text("y", cx));
        let text = palette(&host, cx).read_with(cx, |palette, _| palette.input().to_owned());
        assert_eq!(text, "x".repeat(TEXT_LIMIT));
    }

    #[gpui_kit::test]
    fn criterion_5_escape_or_a_mouse_down_outside_dismisses(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        cx.simulate_input(window, "split");
        mouse_down(window, 320., 60., cx);
        assert_eq!(events(&host, cx), []);
        cx.simulate_keystrokes(window, "escape");
        assert_eq!(events(&host, cx), [PaletteEvent::Dismissed]);
        assert_eq!(focused(window, &host, cx), "before");

        open(window, &host, cx);
        mouse_down(window, 3., 3., cx);
        assert_eq!(events(&host, cx)[1], PaletteEvent::Dismissed);
        assert_eq!(focused(window, &host, cx), "before");

        for (at, dismiss) in [(2, "escape"), (3, "click")] {
            open(window, &host, cx);
            cx.simulate_input(window, "rename");
            cx.simulate_keystrokes(window, "enter a");
            match dismiss {
                "escape" => cx.simulate_keystrokes(window, "escape"),
                _ => mouse_down(window, 3., 3., cx),
            }
            assert_eq!(events(&host, cx)[at..], [PaletteEvent::Dismissed]);
            assert_eq!(focused(window, &host, cx), "before");
        }
    }

    /// With a tab stop in the window, tab and shift-tab move no focus and
    /// type nothing, and the copy key copies nothing.
    #[gpui_kit::test]
    fn tab_shift_tab_and_the_copy_key_do_nothing(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        cx.update_window(window, |_, window, cx| {
            let stack = window.context_stack();
            for key in ["tab", "shift-tab", "cmd-c"] {
                let stroke = Keystroke::parse(key).unwrap();
                let (bindings, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(&[stroke], &stack);
                let actions: Vec<&str> = bindings.iter().map(|b| b.action().name()).collect();
                assert_eq!(actions, Vec::<&str>::new(), "{key} is bound in {stack:?}");
            }
        })
        .unwrap();
        cx.simulate_keystrokes(window, "tab shift-tab cmd-c tab");
        assert_eq!(focused(window, &host, cx), "palette");
        let query = palette(&host, cx).read_with(cx, |palette, _| palette.input().to_owned());
        assert_eq!(query, "");
        let clipboard = cx.update(|cx| cx.read_from_clipboard());
        assert_eq!(clipboard, None);
    }

    /// Marked text is drawn and filters nothing; every key is the input
    /// method's until it commits.
    #[gpui_kit::test]
    fn marked_text_filters_nothing_until_committed(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        input_method(window, &host, cx, |input, cx| {
            input.compose_text(None, "に", None, cx)
        });
        let underlines = cx
            .update_window(window, |_, window, _| window.painted_underlines().len())
            .unwrap();
        assert_eq!(underlines, 1);
        assert_eq!(names(&host, cx).len(), CATALOG.len() - 3);
        cx.simulate_keystrokes(window, "escape down backspace");
        assert_eq!(events(&host, cx), []);
        input_method(window, &host, cx, |input, cx| {
            input.commit_text("split", cx)
        });
        let query = palette(&host, cx).read_with(cx, |palette, _| palette.input().to_owned());
        assert_eq!(query, "split");
        assert_eq!(names(&host, cx), ["pane.split-right", "pane.split-down"]);
        input_method(window, &host, cx, |input, cx| {
            input.compose_text(None, "に", None, cx)
        });
        cx.simulate_keystrokes(window, "down enter");
        assert_eq!(events(&host, cx), []);
        assert_eq!(focused(window, &host, cx), "palette");
    }

    /// Backspace on an empty query or text does nothing; it never goes back
    /// a step.
    #[gpui_kit::test]
    fn backspace_on_nothing_does_nothing(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        cx.simulate_keystrokes(window, "backspace backspace");
        assert_eq!(names(&host, cx).len(), CATALOG.len() - 3);
        cx.simulate_input(window, "rename");
        cx.simulate_keystrokes(window, "enter backspace backspace");
        let asked = palette(&host, cx).read_with(cx, |palette, _| palette.asked());
        assert_eq!(asked.map(|arg| arg.name), Some("title"));
        assert_eq!(events(&host, cx), []);
    }

    /// A palette that closes after the view it took focus from went away
    /// leaves focus alone.
    #[gpui_kit::test]
    fn a_view_gone_before_the_palette_closes_is_not_focused(cx: &mut TestAppContext) {
        let (window, host) = host(cx);
        host.update(cx, |host, cx| {
            host.before = None;
            cx.notify();
        });
        draw(window, cx);
        cx.simulate_keystrokes(window, "escape");
        draw(window, cx);
        assert_eq!(events(&host, cx), [PaletteEvent::Dismissed]);
        assert_eq!(focused(window, &host, cx), "nothing");
    }
}
