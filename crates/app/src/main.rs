//! One Place — Iced spike (plan step 2, decision gate).
//!
//! Renders the static three-pane layout from `mock.html`
//! (190px | 1fr | 320px) with the warm-neutral palette and `#c2410c`
//! accent, a light/dark toggle, keyboard navigation (↑/↓/Enter/Esc/1–4),
//! and a detail-pane slide-in animation with a reduced-motion switch.
//!
//! This file is the decision-gate spike: it proves the visual, scrolling,
//! and keyboard bar for Iced 0.14. The real pipeline UI lands in step 8 by
//! replacing the hardcoded `SPIKE_ITEMS` with `one-place-core` queries; the
//! layout/theme/animation code here carries over unchanged. All Iced code
//! stays in this crate — core and plugins never depend on Iced.

mod theme;

use iced::animation::{Animation, Easing};
use iced::keyboard::key::{Key, Named};
use iced::time::Instant;
use iced::widget::{button, column, container, row, rule, scrollable, space, text};
use iced::{Alignment, Color, Element, Font, Length, Padding, Subscription, Task, Theme};

use theme::Tokens;

/// Rail width from `mock.html` (`grid-template-columns: 190px 1fr 320px`).
const RAIL_WIDTH: f32 = 190.0;
const DETAIL_WIDTH: f32 = 320.0;

fn main() -> iced::Result {
    iced::application(boot, update, view)
        .title("One Place")
        .theme(current_theme)
        .subscription(subscription)
        .window_size(iced::Size::new(1120.0, 720.0))
        .run()
}

fn boot() -> (App, Task<Message>) {
    (App::new(), Task::none())
}

fn current_theme(state: &App) -> Theme {
    if state.dark {
        theme::dark_theme()
    } else {
        theme::light_theme()
    }
}

fn subscription(state: &App) -> Subscription<Message> {
    let mut subs = vec![iced::event::listen_with(
        |event, _status, _window| match event {
            iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                Some(Message::Key {
                    key,
                    command: modifiers.command(),
                })
            }
            _ => None,
        },
    )];

    // The animation clock runs only while the detail pane is sliding.
    if state.detail_slide.is_animating(Instant::now()) {
        subs.push(iced::time::every(std::time::Duration::from_millis(16)).map(|_| Message::Tick));
    }

    Subscription::batch(subs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFilter {
    All,
    Slack,
    Outlook,
    GitLab,
    GitHub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    Mentions,
    Reviews,
    CiFailures,
}

/// One hardcoded spike row, mirroring `mock.html` lines 91–135.
#[derive(Debug, Clone, Copy)]
struct SpikeItem {
    who: &'static str,
    where_: &'static str,
    when: &'static str,
    head: &'static str,
    tag: Option<&'static str>,
    tag_kind: TagKind,
    snip: &'static str,
    avatar: &'static str,
    source: SourceFilter,
    kind: KindFilter,
    unread: bool,
    attention: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Mention,
    Review,
    Ci,
}

const SPIKE_ITEMS: &[SpikeItem] = &[
    SpikeItem {
        who: "Sarah Chen",
        where_: "Slack · #eng-platform",
        when: "9:41",
        head: "Mentioned you",
        tag: Some("@you"),
        tag_kind: TagKind::Mention,
        snip: "can you take a look at MR !482 before standup? CI is green on the latest…",
        avatar: "S",
        source: SourceFilter::Slack,
        kind: KindFilter::Mentions,
        unread: true,
        attention: true,
    },
    SpikeItem {
        who: "GitLab",
        where_: "platform/api",
        when: "9:38",
        head: "Review requested",
        tag: Some("MR !482"),
        tag_kind: TagKind::Review,
        snip: "feat: rate-limit the public v2 endpoints · 14 files changed",
        avatar: "GL",
        source: SourceFilter::GitLab,
        kind: KindFilter::Reviews,
        unread: true,
        attention: true,
    },
    SpikeItem {
        who: "Outlook",
        where_: "Priya Nair",
        when: "9:12",
        head: "Q3 planning — budget sign-off needed",
        tag: None,
        tag_kind: TagKind::Review,
        snip: "Hi team, attaching the revised numbers for Q3. Please confirm by Friday…",
        avatar: "M",
        source: SourceFilter::Outlook,
        kind: KindFilter::Reviews,
        unread: true,
        attention: false,
    },
    SpikeItem {
        who: "GitLab CI",
        where_: "platform/api · main",
        when: "8:57",
        head: "Pipeline failed",
        tag: Some("2 jobs"),
        tag_kind: TagKind::Ci,
        snip: "test: integration suite timeout on auth.spec",
        avatar: "CI",
        source: SourceFilter::GitLab,
        kind: KindFilter::CiFailures,
        unread: false,
        attention: false,
    },
    SpikeItem {
        who: "Tom Alvarez",
        where_: "Slack · DM",
        when: "8:30",
        head: "Sent you the vendor quote",
        tag: None,
        tag_kind: TagKind::Review,
        snip: "PDF attached — same pricing as last quarter, no rush today",
        avatar: "T",
        source: SourceFilter::Slack,
        kind: KindFilter::Mentions,
        unread: false,
        attention: false,
    },
];

#[derive(Debug, Clone)]
enum Message {
    Key { key: Key, command: bool },
    Tick,
    SelectSource(SourceFilter),
    ToggleKindFilter(KindFilter),
    SelectItem(usize),
    ToggleTheme,
    ToggleReducedMotion,
}

struct App {
    dark: bool,
    reduced_motion: bool,
    source: SourceFilter,
    kind_filter: Option<KindFilter>,
    selected: usize,
    detail_open: bool,
    /// Bool animation: false = detail hidden, true = fully shown.
    /// Projected with `interpolate(0.0, 1.0, now)`.
    detail_slide: Animation<bool>,
}

impl App {
    fn new() -> Self {
        Self {
            dark: false,
            reduced_motion: false,
            source: SourceFilter::All,
            kind_filter: None,
            selected: 0,
            detail_open: false,
            detail_slide: Animation::new(false)
                .duration(std::time::Duration::from_millis(220))
                .easing(Easing::EaseOutCubic),
        }
    }

    fn visible_items(&self) -> Vec<(usize, &SpikeItem)> {
        SPIKE_ITEMS
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                (self.source == SourceFilter::All || item.source == self.source)
                    && self.kind_filter.is_none_or(|k| item.kind == k)
            })
            .collect()
    }

    fn set_source(&mut self, source: SourceFilter) {
        self.source = source;
        self.selected = 0;
    }

    fn move_selection(&mut self, delta: i32) {
        let visible = self.visible_items();
        if visible.is_empty() {
            return;
        }
        let current = visible
            .iter()
            .position(|(index, _)| *index == self.selected)
            .unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, visible.len() as i32 - 1) as usize;
        self.selected = visible[next].0;
    }

    fn set_detail(&mut self, open: bool) {
        self.detail_open = open;
        let target = open;
        if self.reduced_motion {
            self.detail_slide = Animation::new(target);
        } else {
            self.detail_slide.go_mut(target, Instant::now());
        }
    }
}

fn update(state: &mut App, message: Message) -> Task<Message> {
    match message {
        Message::Tick => {}
        Message::ToggleTheme => state.dark = !state.dark,
        Message::ToggleReducedMotion => {
            state.reduced_motion = !state.reduced_motion;
            if state.reduced_motion {
                state.detail_slide = Animation::new(state.detail_open);
            }
        }
        Message::SelectSource(source) => state.set_source(source),
        Message::ToggleKindFilter(kind) => {
            state.kind_filter = if state.kind_filter == Some(kind) {
                None
            } else {
                Some(kind)
            };
            state.selected = 0;
        }
        Message::SelectItem(index) => {
            state.selected = index;
            state.set_detail(true);
        }
        Message::Key { key, command } => match key {
            Key::Named(Named::ArrowDown) => state.move_selection(1),
            Key::Named(Named::ArrowUp) => state.move_selection(-1),
            Key::Named(Named::Enter) => state.set_detail(true),
            Key::Named(Named::Escape) => state.set_detail(false),
            Key::Character(ref ch) if command && ch.as_str() == "k" => {
                // ⌘K palette lands in step 8; ⌘K opens the detail as a stand-in.
                state.set_detail(true);
            }
            Key::Character(ref ch) => match ch.as_str() {
                "1" => state.set_source(SourceFilter::All),
                "2" => state.set_source(SourceFilter::Slack),
                "3" => state.set_source(SourceFilter::Outlook),
                "4" => state.set_source(SourceFilter::GitLab),
                "t" => state.dark = !state.dark,
                _ => {}
            },
            _ => {}
        },
    }
    Task::none()
}

fn view(state: &App) -> Element<'_, Message> {
    let tokens = Tokens::for_theme(&current_theme(state));

    let body = column![
        header(state, tokens),
        main_row(state, tokens),
        status_bar(state, tokens),
    ]
    .spacing(0)
    .width(Length::Fill)
    .height(Length::Fill);

    container(body)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(tokens.bg)),
            text_color: Some(tokens.ink),
            ..Default::default()
        })
        .into()
}

fn header(state: &App, t: Tokens) -> Element<'_, Message> {
    let logo = container(text("1").size(13).font(Font {
        weight: iced::font::Weight::Bold,
        ..Font::DEFAULT
    }))
    .width(Length::Fixed(26.0))
    .height(Length::Fixed(26.0))
    .center(Length::Fixed(26.0))
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(t.ink)),
        border: iced::Border {
            radius: 8.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    let titles = column![
        text("One Place").size(15).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text("Everything that needs you, in one window").size(12),
    ]
    .spacing(0);

    let theme_label = if state.dark {
        "☀ Light (t)"
    } else {
        "☾ Dark (t)"
    };
    let motion_label = if state.reduced_motion {
        "Motion: off"
    } else {
        "Motion: on"
    };

    let bar = row![
        logo,
        titles,
        space::horizontal(),
        text("⌘K").size(11),
        text("Search & commands").size(12),
        button(text(motion_label).size(12))
            .on_press(Message::ToggleReducedMotion)
            .padding([6, 10]),
        button(text(theme_label).size(12))
            .on_press(Message::ToggleTheme)
            .padding([6, 10]),
        button(text("⚙ Settings").size(12)).padding([6, 10]),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .padding(Padding {
        top: 12.0,
        right: 18.0,
        bottom: 12.0,
        left: 18.0,
    });

    container(bar)
        .width(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn main_row(state: &App, t: Tokens) -> Element<'_, Message> {
    let progress = state
        .detail_slide
        .interpolate(0.0f32, 1.0f32, Instant::now());
    let detail_width = if state.reduced_motion {
        if state.detail_open {
            DETAIL_WIDTH
        } else {
            0.0
        }
    } else {
        DETAIL_WIDTH * progress
    };

    let mut panes: Vec<Element<'_, Message>> = vec![rail(state, t), inbox_pane(state, t)];

    if detail_width > 0.5 {
        panes.push(detail_pane(state, t, detail_width));
    }

    row(panes)
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn rail(state: &App, t: Tokens) -> Element<'_, Message> {
    let unread =
        |f: &dyn Fn(&SpikeItem) -> bool| SPIKE_ITEMS.iter().filter(|i| f(i) && i.unread).count();

    let src_row = |label: &'static str,
                   dot: Color,
                   count: Option<String>,
                   active: bool,
                   msg: Message,
                   t: Tokens|
     -> Element<'_, Message> {
        let count_el: Element<'_, Message> = match count {
            Some(c) => {
                let zero = c == "0" || c == "off";
                text(c)
                    .size(11)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(if zero { t.faint } else { t.accent })
                    .into()
            }
            None => space::horizontal().into(),
        };

        let dot_el = container(space::horizontal())
            .width(Length::Fixed(8.0))
            .height(Length::Fixed(8.0))
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(dot)),
                border: iced::Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            });

        let content = row![dot_el, text(label).size(13), space::horizontal(), count_el]
            .spacing(9)
            .align_y(Alignment::Center)
            .width(Length::Fill);

        button(container(content).padding(8))
            .width(Length::Fill)
            .on_press(msg)
            .style(move |_theme: &Theme, _status| button::Style {
                background: if active {
                    Some(iced::Background::Color(t.selected))
                } else {
                    None
                },
                border: iced::Border {
                    radius: 9.0.into(),
                    ..Default::default()
                },
                text_color: if active { t.ink } else { t.dim },
                ..Default::default()
            })
            .into()
    };

    let kind_row = |label: &'static str,
                    kind: KindFilter,
                    count: usize,
                    active: bool,
                    t: Tokens|
     -> Element<'_, Message> {
        src_row(
            label,
            t.panel,
            Some(count.to_string()),
            active,
            Message::ToggleKindFilter(kind),
            t,
        )
    };

    let total = unread(&|_| true);
    let content = column![
        micro_label("Sources", t),
        src_row(
            "All sources",
            t.ink,
            Some(total.to_string()),
            state.source == SourceFilter::All,
            Message::SelectSource(SourceFilter::All),
            t,
        ),
        src_row(
            "Slack",
            t.slack,
            Some(unread(&|i| i.source == SourceFilter::Slack).to_string()),
            state.source == SourceFilter::Slack,
            Message::SelectSource(SourceFilter::Slack),
            t,
        ),
        src_row(
            "Outlook",
            t.outlook,
            Some(unread(&|i| i.source == SourceFilter::Outlook).to_string()),
            state.source == SourceFilter::Outlook,
            Message::SelectSource(SourceFilter::Outlook),
            t,
        ),
        src_row(
            "GitLab",
            t.gitlab,
            Some(unread(&|i| i.source == SourceFilter::GitLab).to_string()),
            state.source == SourceFilter::GitLab,
            Message::SelectSource(SourceFilter::GitLab),
            t,
        ),
        src_row(
            "GitHub",
            t.github,
            Some("off".to_string()),
            state.source == SourceFilter::GitHub,
            Message::SelectSource(SourceFilter::GitHub),
            t,
        ),
        space::vertical().height(Length::Fixed(18.0)),
        micro_label("Filters", t),
        kind_row(
            "Mentions",
            KindFilter::Mentions,
            SPIKE_ITEMS
                .iter()
                .filter(|i| i.kind == KindFilter::Mentions && i.unread)
                .count(),
            state.kind_filter == Some(KindFilter::Mentions),
            t,
        ),
        kind_row(
            "Reviews",
            KindFilter::Reviews,
            SPIKE_ITEMS
                .iter()
                .filter(|i| i.kind == KindFilter::Reviews && i.unread)
                .count(),
            state.kind_filter == Some(KindFilter::Reviews),
            t,
        ),
        kind_row(
            "CI failures",
            KindFilter::CiFailures,
            SPIKE_ITEMS
                .iter()
                .filter(|i| i.kind == KindFilter::CiFailures && i.unread)
                .count(),
            state.kind_filter == Some(KindFilter::CiFailures),
            t,
        ),
    ]
    .spacing(2)
    .padding(Padding {
        top: 14.0,
        right: 10.0,
        bottom: 14.0,
        left: 10.0,
    })
    .width(Length::Fixed(RAIL_WIDTH));

    container(content)
        .width(Length::Fixed(RAIL_WIDTH))
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
            border: iced::Border {
                color: t.line,
                width: 0.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn micro_label(label: &'static str, t: Tokens) -> Element<'static, Message> {
    text(label.to_uppercase()).size(10).color(t.faint).into()
}

fn inbox_pane(state: &App, t: Tokens) -> Element<'_, Message> {
    let visible = state.visible_items();
    let rows: Vec<Element<'_, Message>> = visible
        .iter()
        .map(|(index, item)| inbox_row(*index, item, state.selected == *index, t))
        .collect();

    let list = column(rows)
        .spacing(0)
        .padding(Padding {
            top: 4.0,
            right: 6.0,
            bottom: 4.0,
            left: 6.0,
        })
        .width(Length::Fill);

    let head = row![
        text("Inbox").size(15).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text("↑↓ navigate · Enter open · 1–4 switch source · t theme")
            .size(12)
            .color(t.faint),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let body = column![head, scrollable(list).height(Length::Fill)]
        .spacing(10)
        .padding(Padding {
            top: 14.0,
            right: 16.0,
            bottom: 14.0,
            left: 16.0,
        })
        .width(Length::Fill)
        .height(Length::Fill);

    container(body)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            ..Default::default()
        })
        .into()
}

fn inbox_row(index: usize, item: &SpikeItem, selected: bool, t: Tokens) -> Element<'_, Message> {
    // Unread dot: the accent is reserved for "needs you" — attention items
    // get the accent dot; other unread rows get a muted dot.
    let dot_color = if item.attention { t.accent } else { t.dim };
    let marker: Element<'_, Message> = if item.unread {
        container(space::horizontal())
            .width(Length::Fixed(8.0))
            .height(Length::Fixed(8.0))
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(dot_color)),
                border: iced::Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .into()
    } else {
        space()
            .width(Length::Fixed(8.0))
            .height(Length::Fixed(8.0))
            .into()
    };

    let avatar_color = match item.source {
        SourceFilter::Slack => t.slack,
        SourceFilter::Outlook => t.outlook,
        SourceFilter::GitLab => t.gitlab,
        SourceFilter::GitHub => t.github,
        SourceFilter::All => t.dim,
    };

    let avatar = container(
        text(item.avatar)
            .size(11)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .color(Color::WHITE),
    )
    .width(Length::Fixed(30.0))
    .height(Length::Fixed(30.0))
    .center(Length::Fixed(30.0))
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(avatar_color)),
        border: iced::Border {
            radius: 15.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    let mut head_row = row![
        text(item.head).size(13.5),
        space::horizontal(),
        text(item.when).size(11).color(t.faint),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if let Some(tag) = item.tag {
        let (bg, fg) = match item.tag_kind {
            TagKind::Mention => (t.accent_soft, t.accent),
            TagKind::Review => (t.review, t.ok),
            TagKind::Ci => (t.accent_soft, t.danger),
        };
        let tag_el = container(text(tag).size(10.5).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }))
        .padding([2, 7])
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(bg)),
            border: iced::Border {
                radius: 999.0.into(),
                ..Default::default()
            },
            text_color: Some(fg),
            ..Default::default()
        });
        head_row = head_row.push(tag_el);
    }

    let meta = row![
        text(item.who).size(13).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text(item.where_).size(11).color(t.faint),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let text_col = column![meta, head_row, text(item.snip).size(12.5).color(t.dim)]
        .spacing(1)
        .width(Length::Fill);

    let content = row![marker, avatar, text_col]
        .spacing(11)
        .align_y(Alignment::Start)
        .width(Length::Fill)
        .padding(Padding {
            top: 11.0,
            right: 10.0,
            bottom: 11.0,
            left: 8.0,
        });

    let inner = if selected {
        container(content)
            .width(Length::Fill)
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(t.selected)),
                border: iced::Border {
                    color: t.line,
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            })
    } else {
        container(content).width(Length::Fill)
    };

    let with_rule = column![
        button(inner)
            .width(Length::Fill)
            .padding(0)
            .on_press(Message::SelectItem(index))
            .style(move |_theme: &Theme, _status| button::Style {
                background: None,
                border: iced::Border::default(),
                ..Default::default()
            }),
        rule::horizontal(1).style(move |_theme: &Theme| rule::Style {
            color: t.line,
            radius: 0.0.into(),
            fill_mode: rule::FillMode::Full,
            snap: true,
        }),
    ]
    .spacing(0)
    .width(Length::Fill);

    with_rule.into()
}

fn detail_pane(state: &App, t: Tokens, width: f32) -> Element<'_, Message> {
    let item = SPIKE_ITEMS
        .get(state.selected)
        .copied()
        .unwrap_or(SPIKE_ITEMS[0]);

    let kind_label = match item.source {
        SourceFilter::Slack => "Slack",
        SourceFilter::Outlook => "Outlook",
        SourceFilter::GitLab => "GitLab",
        SourceFilter::GitHub => "GitHub",
        SourceFilter::All => "Source",
    };

    let body_text = match item.source {
        SourceFilter::Slack => {
            "@you can you take a look at MR !482 before standup? CI is green on the latest pipeline, and I rebased it this morning so it should be a clean review. The rate-limit logic is in middleware/ratelimit.rs if you want the short version."
        }
        SourceFilter::GitLab => {
            "feat: rate-limit the public v2 endpoints — 14 files changed. Adds a token-bucket limiter per API key with configurable burst, plus integration tests."
        }
        SourceFilter::Outlook => {
            "Hi team, attaching the revised numbers for Q3. Please confirm by Friday so finance can lock the plan."
        }
        _ => item.snip,
    };

    let cta_label = match item.source {
        SourceFilter::Slack => "Open in Slack ↗",
        SourceFilter::Outlook => "Open in Outlook ↗",
        SourceFilter::GitLab => "Open in GitLab ↗",
        SourceFilter::GitHub => "Open in GitHub ↗",
        SourceFilter::All => "Open ↗",
    };

    let body_card = container(text(body_text).size(13.5).color(t.ink))
        .padding(Padding {
            top: 12.0,
            right: 14.0,
            bottom: 12.0,
            left: 14.0,
        })
        .width(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.card)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..Default::default()
        });

    let mut rows: Vec<Element<'_, Message>> = vec![
        micro_label(kind_label, t),
        text(item.where_)
            .size(15)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .into(),
        text(format!("{} · {}", item.who, item.when))
            .size(12.5)
            .color(t.dim)
            .into(),
        body_card.into(),
        button(text(cta_label).size(13).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }))
        .padding([8, 14])
        .style(move |_theme: &Theme, _status| button::Style {
            background: Some(iced::Background::Color(t.ink)),
            border: iced::Border {
                radius: 9.0.into(),
                ..Default::default()
            },
            text_color: t.panel,
            ..Default::default()
        })
        .into(),
    ];

    if item.source == SourceFilter::Slack {
        rows.push(
            row![
                text("●").size(12.5).color(t.ok),
                text("MR !482 — pipeline #12,483 passed · 6m 12s").size(12.5),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
        );
        rows.push(
            row![
                text("●").size(12.5).color(t.faint),
                text("2 approvals still needed · you are reviewer 1 of 2").size(12.5),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
        );
    }

    let content = column(rows)
        .spacing(10)
        .padding(Padding {
            top: 16.0,
            right: 16.0,
            bottom: 16.0,
            left: 16.0,
        })
        .width(Length::Fixed(width));

    container(content)
        .width(Length::Fixed(width))
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn status_bar(state: &App, t: Tokens) -> Element<'_, Message> {
    let total_unread = SPIKE_ITEMS.iter().filter(|i| i.unread).count();
    let mentions = SPIKE_ITEMS
        .iter()
        .filter(|i| i.kind == KindFilter::Mentions && i.unread)
        .count();
    let reviews = SPIKE_ITEMS
        .iter()
        .filter(|i| i.kind == KindFilter::Reviews && i.unread)
        .count();
    let _ = state;

    let summary = format!(
        "{} unread · {} mentions · {} review requested",
        total_unread, mentions, reviews
    );

    let bar = row![
        text(summary).size(12),
        space::horizontal(),
        text("● Slack connected").size(12).color(t.ok),
        text("● Outlook connected").size(12).color(t.ok),
        text("● GitLab connected").size(12).color(t.ok),
        text("○ GitHub off").size(12).color(t.faint),
    ]
    .spacing(18)
    .align_y(Alignment::Center)
    .padding(Padding {
        top: 9.0,
        right: 18.0,
        bottom: 9.0,
        left: 18.0,
    });

    container(bar)
        .width(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}
