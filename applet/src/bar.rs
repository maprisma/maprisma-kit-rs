//! The applet itself: one icon in the COSMIC panel, an optional tooltip, a click (on press, as
//! COSMIC's own applets) that runs the app's toggle, and a watch loop that turns the app's files
//! into the icon's state. An app describes its icon in a [`Bar`] and its loop in a [`Watch`] and
//! starts it with [`run`]; everything else (the libcosmic application, the panel's size and
//! padding, the accent colour, the badge, the autosize wrapper, the transparent applet style, the
//! language follow, sending only changes) is the same for all.
//!
//! ```ignore
//! struct Radio;
//! impl Bar for Radio {
//!     const APP_ID: &'static str = "io.github.ubruckhaus.CosmicMaprismaRadio";
//!     const AUTOSIZE_ID: &'static str = "radio-autosize";
//!     type State = State;
//!     type Watch = RadioWatch;
//!     fn face(state: &State) -> Face { Face::symbolic(icon(state)).accent(state.playing) }
//!     fn tooltip(state: &State) -> Option<String> { Some(line(state)) }
//!     fn click(_: &State) { toggle::click_session() }
//! }
//! fn main() -> cosmic::iced::Result { maprisma_kit_applet::bar::run::<Radio>() }
//! ```
use std::fmt::Debug;
use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use cosmic::app::{Core, Task};
use cosmic::applet::cosmic_panel_config::PanelAnchor;
use cosmic::iced::widget::svg as iced_svg;
use cosmic::iced::{Alignment, Subscription};
use cosmic::widget::{Id, autosize, button, icon, row, text, tooltip};
use cosmic::{Element, theme};

use crate::watch::Dedup;

/// What the icon shows for a state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Face {
    /// The icon's name in the icon theme.
    pub icon: &'static str,
    /// Drawn as a symbolic icon (recoloured to the panel's text colour). All family applets are,
    /// except Launcher's full-colour icon.
    pub symbolic: bool,
    /// In the panel's accent colour (the family's "on": playing, running, shown).
    pub accent: bool,
    /// A short text after the icon (a count, "!"); none when empty or None.
    pub badge: Option<String>,
}

impl Face {
    /// A symbolic icon, not in the accent, without a badge.
    pub fn symbolic(icon: &'static str) -> Self {
        Face { icon, symbolic: true, accent: false, badge: None }
    }

    /// A full-colour icon (not recoloured).
    pub fn plain(icon: &'static str) -> Self {
        Face { symbolic: false, ..Self::symbolic(icon) }
    }

    pub fn accent(mut self, accent: bool) -> Self {
        self.accent = accent;
        self
    }

    pub fn badge(mut self, badge: Option<String>) -> Self {
        self.badge = badge.filter(|b| !b.is_empty());
        self
    }
}

/// Where the tooltip opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TooltipAt {
    /// Away from the panel's edge, into the screen (below a top panel, right of a left one).
    #[default]
    PanelSide,
    /// Always below the icon (what Mail, Price Watch and AI Monitor have done so far).
    Bottom,
}

/// The tooltip position that opens away from a panel on `anchor`'s edge.
pub fn tooltip_position(anchor: PanelAnchor) -> tooltip::Position {
    match anchor {
        PanelAnchor::Top => tooltip::Position::Bottom,
        PanelAnchor::Bottom => tooltip::Position::Top,
        PanelAnchor::Left => tooltip::Position::Right,
        PanelAnchor::Right => tooltip::Position::Left,
    }
}

/// The icon's padding along the panel: `[vertical, horizontal]` for iced (horizontal padding on a
/// top or bottom panel, vertical on a side panel).
pub fn padding(anchor: PanelAnchor, padding: u16) -> [u16; 2] {
    if matches!(anchor, PanelAnchor::Top | PanelAnchor::Bottom) { [0, padding] } else { [padding, 0] }
}

/// One family applet: its ids, its look for a state, and its click.
pub trait Bar: 'static {
    /// The applet's id: its desktop entry, its icon names, COSMIC's panel configuration.
    const APP_ID: &'static str;
    /// The autosize widget's id (keep the app's old one).
    const AUTOSIZE_ID: &'static str;
    /// Puts the desktop's fonts into libcosmic at start and in every view ([`crate::fonts`]),
    /// as the applets without a watch loop always did.
    const KEEP_FONTS: bool = false;
    /// Where the tooltip opens.
    const TOOLTIP_AT: TooltipAt = TooltipAt::PanelSide;

    /// What the icon shows; [`Default`] until the watch loop sends the first one.
    type State: Clone + Debug + Default + PartialEq + Send + 'static;
    /// The loop that reads it ([`Still`] for an icon that never changes).
    type Watch: Watch<State = Self::State>;

    /// Runs once when the applet starts, before its first view (Mail starts itself in the
    /// background here).
    fn init() {}

    /// The icon for `state`.
    fn face(state: &Self::State) -> Face;

    /// The tooltip's text for `state` (lines joined by `\n`); None: no tooltip.
    fn tooltip(_state: &Self::State) -> Option<String> {
        None
    }

    /// A click on the icon (on press). Must not block: start the toggle on a thread or as a
    /// detached process.
    fn click(state: &Self::State);
}

/// The applet's watch loop: built inside the applet's subscription, then every [`Watch::PERIOD`]
/// the language is checked and the state read; the state is sent to the applet when it (or the
/// language) changed.
pub trait Watch: Send + Sized + 'static {
    type State: Clone + PartialEq + Send + 'static;
    /// How long the loop sleeps between two looks.
    const PERIOD: Duration;
    /// False: the applet has no subscription at all ([`Still`]).
    const ACTIVE: bool = true;

    /// The loop's own state (readers, paths), built once when the subscription starts; None: no
    /// loop at all.
    fn start() -> Option<Self>;

    /// True when the language changed (and was set): the state is sent again for the new texts.
    /// Usually [`crate::watch::Language::check`].
    fn language_changed(&mut self) -> bool {
        false
    }

    /// The state now.
    fn read(&mut self) -> impl Future<Output = Self::State> + Send;
}

/// The [`Watch`] of an icon that never changes: no loop.
pub struct Still<S>(PhantomData<fn() -> S>);

impl<S: Clone + PartialEq + Send + Default + 'static> Watch for Still<S> {
    type State = S;
    const PERIOD: Duration = Duration::from_secs(3600);
    const ACTIVE: bool = false;

    fn start() -> Option<Self> {
        None
    }

    fn read(&mut self) -> impl Future<Output = S> + Send {
        std::future::ready(S::default())
    }
}

/// Starts the applet `B` (the whole of an applet's `main`).
pub fn run<B: Bar>() -> cosmic::iced::Result {
    if B::KEEP_FONTS {
        crate::fonts::keep_fonts();
    }
    cosmic::applet::run::<Applet<B>>(())
}

/// The libcosmic application behind [`run`].
pub struct Applet<B: Bar> {
    core: Core,
    state: B::State,
    autosize: Id,
}

#[derive(Debug, Clone)]
pub enum Message<S> {
    /// The icon was pressed.
    Toggle,
    /// The watch loop's new state.
    State(S),
}

fn watch_stream<B: Bar>() -> impl cosmic::iced::futures::Stream<Item = Message<B::State>> {
    cosmic::iced::stream::channel(8, |mut output: cosmic::iced::futures::channel::mpsc::Sender<Message<B::State>>| async move {
        let Some(mut watch) = B::Watch::start() else { return };
        let mut dedup = Dedup::default();
        loop {
            let language_changed = watch.language_changed();
            let now = watch.read().await;
            // sent on only when it changed (or the language did); a full channel retries
            if dedup.due(language_changed, &now) && output.try_send(Message::State(now.clone())).is_ok() {
                dedup.sent(now);
            }
            tokio::time::sleep(<B::Watch as Watch>::PERIOD).await;
        }
    })
}

impl<B: Bar> cosmic::Application for Applet<B> {
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    type Message = Message<B::State>;
    const APP_ID: &'static str = B::APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: ()) -> (Self, Task<Self::Message>) {
        B::init();
        (Self { core, state: B::State::default(), autosize: Id::new(B::AUTOSIZE_ID) }, Task::none())
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        if <B::Watch as Watch>::ACTIVE { Subscription::run(watch_stream::<B>) } else { Subscription::none() }
    }

    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::Toggle => B::click(&self.state),
            Message::State(state) => self.state = state,
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Self::Message> {
        if B::KEEP_FONTS {
            crate::fonts::keep_fonts();
        }
        let anchor = self.core.applet.anchor;
        let size = self.core.applet.suggested_size(true).0;
        let face = B::face(&self.state);
        let mut bar_icon = icon::from_name(face.icon).size(size);
        if face.symbolic {
            bar_icon = bar_icon.symbolic(true);
        }
        let mut bar_icon = bar_icon.icon();
        if face.accent {
            // in the accent while it is "on", as every Maprisma bar icon
            bar_icon = bar_icon.class(theme::Svg::custom(|theme: &cosmic::Theme| iced_svg::Style {
                color: Some(theme.cosmic().accent_color().into()),
            }));
        }
        let content: Element<'_, Self::Message> = match face.badge {
            Some(badge) if !badge.is_empty() => row![bar_icon, text::caption(badge)].spacing(2).align_y(Alignment::Center).into(),
            _ => bar_icon.into(),
        };
        let button = button::custom(content)
            .padding(padding(anchor, self.core.applet.suggested_padding(true).0))
            .on_press_down(Message::Toggle)
            .class(theme::Button::AppletIcon);
        let content: Element<'_, Self::Message> = match B::tooltip(&self.state) {
            Some(tip) => {
                let position = match B::TOOLTIP_AT {
                    TooltipAt::PanelSide => tooltip_position(anchor),
                    TooltipAt::Bottom => tooltip::Position::Bottom,
                };
                cosmic::widget::tooltip(button, text::body(tip), position).into()
            }
            None => button.into(),
        };
        autosize::autosize(content, self.autosize.clone()).into()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}
