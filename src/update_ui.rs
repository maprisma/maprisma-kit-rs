//! `libcosmic` UI widgets and async task helpers for [`crate::update`].
//!
//! Holds no hardcoded translation tables: callers pass localized [`UpdateLabels`] from their own
//! `i18n` module, or use [`UpdateLabels::default`] for plain English strings.

use std::rc::Rc;

use cosmic::iced::widget::{container as iced_container, svg as iced_svg, text as iced_text};
use cosmic::iced::{Alignment, Background, Border, Color, Length};
use cosmic::widget::{
    button, column, container, divider, row, settings, space, svg, text, tooltip,
};
use cosmic::{Element, theme};

use crate::update::{
    Action, CompatState, InstallMode, Prefs, Progress, Restart, Schedule, Status, UpdateApp,
};

// Inline symbolic SVGs so glyphs stay crisp across COSMIC, KDE, and Hyprland icon themes.
const GLYPH_ARROW_UP: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path fill="currentColor" d="M8 2.2a.75.75 0 0 1 .53.22l4.25 4.25a.75.75 0 1 1-1.06 1.06L8.75 4.76V13a.75.75 0 0 1-1.5 0V4.76L4.28 7.73a.75.75 0 0 1-1.06-1.06l4.25-4.25A.75.75 0 0 1 8 2.2z"/></svg>"#;
const GLYPH_WARN: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path fill="currentColor" d="M7.13 2.5a1 1 0 0 1 1.74 0l5.6 9.8A1 1 0 0 1 13.6 13.8H2.4a1 1 0 0 1-.87-1.5l5.6-9.8zM8 5.75a.75.75 0 0 0-.75.75v3a.75.75 0 0 0 1.5 0v-3A.75.75 0 0 0 8 5.75zm0 6.5a.9.9 0 1 0 0-1.8.9.9 0 0 0 0 1.8z"/></svg>"#;
const GLYPH_INFO: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path fill="currentColor" d="M8 1.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13zm0 2.75a.9.9 0 1 1 0 1.8.9.9 0 0 1 0-1.8zM7.25 7h1.5v4.5h-1.5V7z"/></svg>"#;

/// Localized UI strings for the update header badge, menu, settings section, and progress banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateLabels {
    pub update_available: String,
    pub update_needed: String,
    pub compat_note: String,
    pub up_to_date: String,
    pub checking: String,
    pub downloading: String,
    pub verifying: String,
    pub installing: String,
    pub restarting: String,
    pub update_now: String,
    pub update_via_settings: String,
    pub open_release_page: String,
    pub pacman_hint: String,
    pub release_notes: String,
    pub check_now: String,
    pub check_again: String,
    pub update_settings: String,
    pub section_title: String,
    pub schedule_label: String,
    pub schedule_off: String,
    pub schedule_startup: String,
    pub schedule_daily: String,
    pub schedule_weekly: String,
    pub compat_toggle_label: String,
    pub compat_toggle_desc: String,
    pub status_label: String,
    pub version_label: String,
    pub last_checked_label: String,
    pub never_checked: String,
    pub install_mode_label: String,
    pub mode_appimage: String,
    pub mode_tarball: String,
    pub mode_system: String,
    pub mode_dev: String,
    pub mode_unknown: String,
    pub dev_disabled_hint: String,
    pub dismiss: String,
    /// Template where `{0}` is target version and `{1}` is the advisory summary.
    pub fixes_template: String,
    /// Template where `{0}` is current version and `{1}` is latest version.
    pub version_delta_template: String,
    /// Template where `{0}` is the failure reason.
    pub error_template: String,
}

impl Default for UpdateLabels {
    fn default() -> Self {
        Self {
            update_available: "Update available".into(),
            update_needed: "Update needed".into(),
            compat_note: "Compatibility note".into(),
            up_to_date: "Up to date".into(),
            checking: "Checking for updates…".into(),
            downloading: "Downloading update…".into(),
            verifying: "Verifying checksum…".into(),
            installing: "Installing update…".into(),
            restarting: "Restarting…".into(),
            update_now: "Update now".into(),
            update_via_settings: "Update with Maprisma Settings".into(),
            open_release_page: "Open release page".into(),
            pacman_hint: "Update via pacman (sudo pacman -Syu)".into(),
            release_notes: "Release notes".into(),
            check_now: "Check now".into(),
            check_again: "Check again".into(),
            update_settings: "Update settings".into(),
            section_title: "Updates".into(),
            schedule_label: "Check for updates".into(),
            schedule_off: "Off".into(),
            schedule_startup: "On startup".into(),
            schedule_daily: "Daily".into(),
            schedule_weekly: "Weekly".into(),
            compat_toggle_label: "Desktop compatibility hints".into(),
            compat_toggle_desc: "Warn when a desktop or library upgrade affects this app".into(),
            status_label: "Status".into(),
            version_label: "Current version".into(),
            last_checked_label: "Last checked".into(),
            never_checked: "Never".into(),
            install_mode_label: "Install type".into(),
            mode_appimage: "AppImage".into(),
            mode_tarball: "User install".into(),
            mode_system: "System package".into(),
            mode_dev: "Development build".into(),
            mode_unknown: "Manual install".into(),
            dev_disabled_hint: "Self-update is disabled in development builds.".into(),
            dismiss: "Dismiss".into(),
            fixes_template: "Update to {0} fixes: {1}".into(),
            version_delta_template: "{0} → {1}".into(),
            error_template: "Update failed: {0}".into(),
        }
    }
}

impl UpdateLabels {
    pub fn schedule_text(&self, schedule: Schedule) -> &str {
        match schedule {
            Schedule::Off => &self.schedule_off,
            Schedule::Startup => &self.schedule_startup,
            Schedule::Daily => &self.schedule_daily,
            Schedule::Weekly => &self.schedule_weekly,
        }
    }

    pub fn mode_text(&self, mode: InstallMode) -> &str {
        match mode {
            InstallMode::AppImage => &self.mode_appimage,
            InstallMode::UserTarball => &self.mode_tarball,
            InstallMode::System => &self.mode_system,
            InstallMode::Dev => &self.mode_dev,
            InstallMode::Unknown => &self.mode_unknown,
        }
    }

    pub fn format_delta(&self, current: &str, latest: &str) -> String {
        self.version_delta_template
            .replace("{0}", current)
            .replace("{1}", latest)
    }

    pub fn format_fixes(&self, version: &str, summary: &str) -> String {
        self.fixes_template
            .replace("{0}", version)
            .replace("{1}", summary)
    }

    pub fn format_error(&self, reason: &str) -> String {
        self.error_template.replace("{0}", reason)
    }
}

/// Messages produced by [`header_button`], [`header_menu`], [`settings_section`], and
/// [`progress_view`].
#[derive(Debug, Clone)]
pub enum UpdateMsg {
    ToggleMenu,
    Check,
    UpdateNow,
    UpdateViaSettings,
    OpenReleaseNotes,
    OpenSettings,
    SetSchedule(Schedule),
    SetCompat(bool),
    CheckFinished(Status),
    Progress(Progress),
    UpdateFinished(Result<Restart, String>),
    DismissError,
}

/// Formats an ISO-8601 UTC `checked_at` timestamp into human-friendly local `YYYY-MM-DD HH:MM`.
///
/// Falls back to the trimmed raw string if parsing fails.
pub fn format_checked_at(raw: &str) -> String {
    if let Some(ts) = crate::update::parse_utc(raw) {
        crate::update::format_local_hm(ts)
    } else {
        raw.trim().to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Accent,
    Warning,
    Danger,
    Neutral,
}

fn tone_color(theme: &cosmic::Theme, tone: Tone) -> Color {
    let c = theme.cosmic();
    match tone {
        Tone::Accent => Color::from(c.accent_color()),
        Tone::Warning => Color::from(c.warning_color()),
        Tone::Danger => Color::from(c.destructive_color()),
        Tone::Neutral => Color::from(c.on_bg_color()),
    }
}

fn dim_text(theme: &cosmic::Theme) -> iced_text::Style {
    let mut color = Color::from(theme.cosmic().on_bg_color());
    color.a = 0.65;
    iced_text::Style {
        color: Some(color),
        ..Default::default()
    }
}

fn tinted_glyph<'a>(bytes: &'static [u8], size: f32, tone: Tone) -> svg::Svg<'a, cosmic::Theme> {
    svg(svg::Handle::from_memory(bytes))
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .class(theme::Svg::custom(move |t: &cosmic::Theme| iced_svg::Style {
            color: Some(tone_color(t, tone)),
        }))
}

fn banner_style(tone: Tone) -> theme::Container<'static> {
    theme::Container::custom(move |theme: &cosmic::Theme| {
        let base = tone_color(theme, tone);
        let mut bg = base;
        bg.a = if tone == Tone::Neutral { 0.08 } else { 0.14 };
        let mut border = base;
        border.a = if tone == Tone::Neutral { 0.25 } else { 0.48 };
        iced_container::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                color: border,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    })
}

fn menu_card_style() -> theme::Container<'static> {
    theme::Container::custom(|theme: &cosmic::Theme| {
        let c = theme.cosmic();
        let bg = Color::from(c.bg_component_color());
        let mut border = Color::from(c.on_bg_color());
        border.a = 0.18;
        iced_container::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                color: border,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..Default::default()
        }
    })
}

fn badge_summary(status: &Status, labels: &UpdateLabels) -> Option<(Tone, &'static [u8], String, String)> {
    let has_update = status.has_update();
    let delta = status
        .latest
        .as_ref()
        .filter(|_| has_update)
        .map(|r| labels.format_delta(&status.current, &r.version));

    if status.compat.state == CompatState::UpdateNeeded {
        let detail = if !status.compat.missing_libs.is_empty() {
            status.compat.missing_libs.join(", ")
        } else if let Some(hit) = status.compat.hits.first() {
            hit.hint.clone()
        } else {
            labels.update_needed.clone()
        };
        let tip = if let Some(ref rel) = status.latest
            && has_update
            && status.compat.fixed_in.is_some()
        {
            labels.format_fixes(&rel.version, &detail)
        } else if let Some(ref d) = delta {
            format!("{} ({d}) — {detail}", labels.update_needed)
        } else {
            format!("{} — {detail}", labels.update_needed)
        };
        return Some((Tone::Warning, GLYPH_WARN, labels.update_needed.clone(), tip));
    }

    if has_update {
        let d = delta.unwrap_or_default();
        let tip = if let Some(hit) = status.compat.hits.first() {
            format!("{} ({d}) — {}", labels.update_available, hit.title)
        } else {
            format!("{} ({d})", labels.update_available)
        };
        return Some((Tone::Accent, GLYPH_ARROW_UP, labels.update_available.clone(), tip));
    }

    if status.compat.state == CompatState::Note {
        let detail = status
            .compat
            .hits
            .first()
            .map(|h| h.hint.clone())
            .unwrap_or_else(|| labels.compat_note.clone());
        let tip = format!("{} — {detail}", labels.compat_note);
        return Some((Tone::Neutral, GLYPH_INFO, labels.compat_note.clone(), tip));
    }

    None
}

/// Compact themed header badge button with tooltip.
///
/// Returns `None` when the app is up to date and compatibility is `Ok`/`Unknown` (zero clutter).
pub fn header_button<'a, M>(
    status: &'a Status,
    menu_open: bool,
    labels: &'a UpdateLabels,
    map: impl Fn(UpdateMsg) -> M + 'static,
) -> Option<Element<'a, M>>
where
    M: Clone + 'static,
{
    let (tone, glyph, _title, tip_text) = badge_summary(status, labels)?;
    let icon_el = tinted_glyph(glyph, 16.0, tone);
    let badge = container(icon_el)
        .padding([4, 6])
        .class(banner_style(tone));
    let btn = button::custom(badge)
        .padding(0)
        .class(if menu_open {
            theme::Button::Suggested
        } else {
            theme::Button::Icon
        })
        .on_press(map(UpdateMsg::ToggleMenu));

    Some(
        tooltip(
            btn,
            text::body(tip_text),
            tooltip::Position::Bottom,
        )
        .into(),
    )
}

/// Compact dropdown/card menu shown when the user clicks [`header_button`].
pub fn header_menu<'a, M>(
    status: &'a Status,
    busy: bool,
    labels: &'a UpdateLabels,
    map: impl Fn(UpdateMsg) -> M + 'static,
) -> Element<'a, M>
where
    M: Clone + 'static,
{
    let map = Rc::new(map);
    let has_update = status.has_update();
    let (tone, heading_str) = if status.compat.state == CompatState::UpdateNeeded {
        (Tone::Warning, labels.update_needed.as_str())
    } else if has_update {
        (Tone::Accent, labels.update_available.as_str())
    } else if status.compat.state == CompatState::Note {
        (Tone::Neutral, labels.compat_note.as_str())
    } else {
        (Tone::Neutral, labels.up_to_date.as_str())
    };

    let mut body = column![].spacing(8);

    let mut head_row = row![text::heading(heading_str)].spacing(8).align_y(Alignment::Center);
    if let Some(ref rel) = status.latest
        && has_update
    {
        head_row = head_row.push(space::horizontal().width(Length::Fill));
        head_row = head_row.push(
            text::caption(labels.format_delta(&status.current, &rel.version))
                .class(theme::Text::Custom(dim_text)),
        );
    }
    body = body.push(head_row);

    if !status.compat.missing_libs.is_empty() {
        body = body.push(
            container(text::caption(format!(
                "{}: {}",
                labels.update_needed,
                status.compat.missing_libs.join(", ")
            )))
            .padding([6, 8])
            .width(Length::Fill)
            .class(banner_style(Tone::Warning)),
        );
    }
    for hit in status.compat.hits.iter().take(3) {
        body = body.push(
            container(column![
                text::caption_heading(hit.title.as_str()),
                text::caption(hit.hint.as_str()).class(theme::Text::Custom(dim_text)),
            ]
            .spacing(2))
            .padding([6, 8])
            .width(Length::Fill)
            .class(banner_style(tone)),
        );
    }

    if status.mode == InstallMode::Dev {
        body = body.push(
            text::caption(&labels.dev_disabled_hint).class(theme::Text::Custom(dim_text)),
        );
    }

    if status.action == Action::PacmanHint {
        body = body.push(text::caption(&labels.pacman_hint).class(theme::Text::Custom(dim_text)));
    }

    body = body.push(divider::horizontal::default());

    let mut actions = column![].spacing(6);

    match status.action {
        Action::UpdateNow => {
            actions = actions.push(
                button::suggested(&labels.update_now)
                    .width(Length::Fill)
                    .on_press_maybe((!busy).then(|| map(UpdateMsg::UpdateNow))),
            );
        }
        Action::ViaSettings => {
            actions = actions.push(
                button::suggested(&labels.update_via_settings)
                    .width(Length::Fill)
                    .on_press_maybe((!busy).then(|| map(UpdateMsg::UpdateViaSettings))),
            );
        }
        Action::OpenReleasePage | Action::PacmanHint if status.latest.is_some() => {
            actions = actions.push(
                button::suggested(&labels.open_release_page)
                    .width(Length::Fill)
                    .on_press(map(UpdateMsg::OpenReleaseNotes)),
            );
        }
        _ => {}
    }

    let mut secondary = row![].spacing(6).align_y(Alignment::Center);
    if status.latest.is_some() && !matches!(status.action, Action::OpenReleasePage | Action::PacmanHint) {
        secondary = secondary.push(
            button::standard(&labels.release_notes).on_press(map(UpdateMsg::OpenReleaseNotes)),
        );
    }
    secondary = secondary.push(
        button::standard(&labels.check_again)
            .on_press_maybe((!busy).then(|| map(UpdateMsg::Check))),
    );
    secondary = secondary.push(
        button::text(&labels.update_settings).on_press(map(UpdateMsg::OpenSettings)),
    );
    actions = actions.push(secondary);

    body = body.push(actions);

    container(body)
        .padding(12)
        .width(Length::Fill)
        .class(menu_card_style())
        .into()
}

/// Native `libcosmic` Settings section (`settings::section` + `settings::item`) for update
/// schedule, compatibility hints toggle, current status, and manual check/update actions.
pub fn settings_section<'a, M>(
    status: &'a Status,
    prefs: &Prefs,
    busy: bool,
    labels: &'a UpdateLabels,
    map: impl Fn(UpdateMsg) -> M + 'static,
) -> Element<'a, M>
where
    M: Clone + 'static,
{
    let map = Rc::new(map);

    // Schedule picker (compact 4-option row, works in both standalone windows and panel popups).
    let mut schedule_row = row![].spacing(4).align_y(Alignment::Center);
    for choice in Schedule::ALL {
        let active = prefs.schedule == choice;
        let btn = if active {
            button::suggested(labels.schedule_text(choice))
        } else {
            button::standard(labels.schedule_text(choice))
        };
        schedule_row = schedule_row.push(
            btn.padding([4, 8])
                .on_press(map(UpdateMsg::SetSchedule(choice))),
        );
    }

    // Desktop compatibility hints toggler.
    let map_compat = Rc::clone(&map);
    let compat_item = settings::item::builder(labels.compat_toggle_label.as_str())
        .description(labels.compat_toggle_desc.as_str())
        .toggler(prefs.compat, move |on| map_compat(UpdateMsg::SetCompat(on)));

    // Status summary column.
    let state_text = if status.compat.state == CompatState::UpdateNeeded {
        labels.update_needed.clone()
    } else if status.has_update() {
        let ver = status
            .latest
            .as_ref()
            .map(|r| labels.format_delta(&status.current, &r.version))
            .unwrap_or_else(|| status.current.clone());
        format!("{} ({ver})", labels.update_available)
    } else if status.compat.state == CompatState::Note {
        labels.compat_note.clone()
    } else {
        labels.up_to_date.clone()
    };

    let checked_str = status
        .checked_at
        .as_deref()
        .map(format_checked_at)
        .unwrap_or_else(|| labels.never_checked.clone());

    let mut status_lines = column![
        text::body(state_text),
        text::caption(format!(
            "{}: {} · {}: {} · {}: {}",
            labels.version_label,
            status.current,
            labels.install_mode_label,
            labels.mode_text(status.mode),
            labels.last_checked_label,
            checked_str,
        ))
        .class(theme::Text::Custom(dim_text)),
    ]
    .spacing(2);

    if status.mode == InstallMode::Dev {
        status_lines = status_lines.push(
            text::caption(&labels.dev_disabled_hint).class(theme::Text::Custom(dim_text)),
        );
    } else if status.action == Action::PacmanHint {
        status_lines = status_lines.push(
            text::caption(&labels.pacman_hint).class(theme::Text::Custom(dim_text)),
        );
    }
    if let Some(ref err) = status.error {
        status_lines = status_lines.push(text::caption(labels.format_error(err)));
    }

    // Action buttons row.
    let mut actions = row![
        button::standard(&labels.check_now).on_press_maybe((!busy).then(|| map(UpdateMsg::Check))),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    match status.action {
        Action::UpdateNow => {
            actions = actions.push(
                button::suggested(&labels.update_now)
                    .on_press_maybe((!busy).then(|| map(UpdateMsg::UpdateNow))),
            );
        }
        Action::ViaSettings => {
            actions = actions.push(
                button::suggested(&labels.update_via_settings)
                    .on_press_maybe((!busy).then(|| map(UpdateMsg::UpdateViaSettings))),
            );
        }
        Action::OpenReleasePage | Action::PacmanHint if status.latest.is_some() => {
            actions = actions.push(
                button::suggested(&labels.open_release_page)
                    .on_press(map(UpdateMsg::OpenReleaseNotes)),
            );
        }
        _ => {}
    }

    settings::section()
        .title(labels.section_title.as_str())
        .add(settings::item(labels.schedule_label.as_str(), schedule_row))
        .add(compat_item)
        .add(settings::item(labels.status_label.as_str(), status_lines))
        .add(settings::item_row(vec![
            space::horizontal().width(Length::Fill).into(),
            actions.into(),
        ]))
        .into()
}

/// Compact progress/error banner for an active or failed update.
pub fn progress_view<'a, M>(
    progress: &'a Progress,
    labels: &'a UpdateLabels,
    map: impl Fn(UpdateMsg) -> M + 'static,
) -> Element<'a, M>
where
    M: Clone + 'static,
{
    let map = Rc::new(map);
    match progress {
        Progress::Checking => container(text::body(&labels.checking))
            .padding([8, 12])
            .width(Length::Fill)
            .class(banner_style(Tone::Accent))
            .into(),
        Progress::Downloading { got, total } => {
            let detail = match total {
                Some(t) if *t > 0 => format!(
                    "{} ({:.1} / {:.1} MB)",
                    labels.downloading,
                    *got as f64 / (1024.0 * 1024.0),
                    *t as f64 / (1024.0 * 1024.0),
                ),
                _ => format!(
                    "{} ({:.1} MB)",
                    labels.downloading,
                    *got as f64 / (1024.0 * 1024.0),
                ),
            };
            let mut col = column![text::body(detail)].spacing(6);
            if let Some(t) = total
                && *t > 0
            {
                let frac = (*got as f32 / *t as f32).clamp(0.0, 1.0);
                col = col.push(
                    cosmic::widget::determinate_linear(frac)
                        .width(Length::Fill),
                );
            }
            container(col)
                .padding([8, 12])
                .width(Length::Fill)
                .class(banner_style(Tone::Accent))
                .into()
        }
        Progress::Verifying => container(text::body(&labels.verifying))
            .padding([8, 12])
            .width(Length::Fill)
            .class(banner_style(Tone::Accent))
            .into(),
        Progress::Installing => container(text::body(&labels.installing))
            .padding([8, 12])
            .width(Length::Fill)
            .class(banner_style(Tone::Warning))
            .into(),
        Progress::Restarting => container(text::body(&labels.restarting))
            .padding([8, 12])
            .width(Length::Fill)
            .class(banner_style(Tone::Accent))
            .into(),
        Progress::Failed(reason) => {
            let body = column![
                text::body(labels.format_error(reason)),
                row![
                    space::horizontal().width(Length::Fill),
                    button::standard(&labels.open_release_page)
                        .on_press(map(UpdateMsg::OpenReleaseNotes)),
                    button::text(&labels.dismiss).on_press(map(UpdateMsg::DismissError)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(8);
            container(body)
                .padding([8, 12])
                .width(Length::Fill)
                .class(banner_style(Tone::Danger))
                .into()
        }
    }
}

/// Async helper ready for `cosmic::Task::perform`: runs [`crate::update::check`] on a dedicated
/// background thread when `force` is true or [`crate::update::is_due`] returns true, otherwise
/// returns `None` immediately.
pub async fn check_if_due(app: &'static UpdateApp, force: bool) -> Option<Status> {
    let (tx, rx) = cosmic::iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let out = if force || crate::update::is_due(app, crate::update::now_unix()) {
            match crate::update::check(app, force) {
                Ok(st) => Some(st),
                Err(e) => {
                    let mut st = crate::update::load_status(app);
                    st.error = Some(e.message);
                    Some(st)
                }
            }
        } else {
            None
        };
        let _ = tx.send(out);
    });
    rx.await.ok().flatten()
}

/// Async helper ready for `cosmic::Task::perform`: runs [`crate::update::update`] on a dedicated
/// background thread and returns `Result<Restart, String>`.
pub async fn run_update(app: &'static UpdateApp) -> Result<Restart, String> {
    let (tx, rx) = cosmic::iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let res = crate::update::update(app, |_| {}).map_err(|e| e.message);
        let _ = tx.send(res);
    });
    rx.await
        .map_err(|_| "Update task cancelled".to_string())?
}

/// Streaming `cosmic::Task` helper that emits live [`UpdateMsg::Progress`] events during download,
/// verification, and installation, finishing with [`UpdateMsg::UpdateFinished`].
pub fn run_update_task<M>(
    app: &'static UpdateApp,
    map: impl Fn(UpdateMsg) -> M + Send + 'static,
) -> cosmic::Task<M>
where
    M: Send + 'static,
{
    let (mut tx, rx) = cosmic::iced::futures::channel::mpsc::channel::<UpdateMsg>(32);
    std::thread::spawn(move || {
        let res = crate::update::update(app, |p| send_progress(&mut tx, p))
        .map_err(|e| e.message);
        let _ = cosmic::iced::futures::executor::block_on(
            cosmic::iced::futures::SinkExt::send(&mut tx, UpdateMsg::UpdateFinished(res)),
        );
    });
    cosmic::task::stream(cosmic::iced::futures::StreamExt::map(rx, map))
}

/// Sends `p` to the UI: download ticks may be dropped when the channel is full (the next one
/// catches up), every other state (Checking, Verifying, Installing, Restarting, Failed) waits
/// for room so the banner never misses a step.
fn send_progress(
    tx: &mut cosmic::iced::futures::channel::mpsc::Sender<UpdateMsg>,
    p: Progress,
) {
    if matches!(p, Progress::Downloading { .. }) {
        let _ = tx.try_send(UpdateMsg::Progress(p));
    } else {
        let _ = cosmic::iced::futures::executor::block_on(cosmic::iced::futures::SinkExt::send(
            tx,
            UpdateMsg::Progress(p),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{Compat, CompatHit, Release};

    #[test]
    fn terminal_progress_is_never_dropped() {
        let (mut tx, rx) = cosmic::iced::futures::channel::mpsc::channel::<UpdateMsg>(1);
        let sender = std::thread::spawn(move || {
            for got in 0..50 {
                send_progress(&mut tx, Progress::Downloading { got, total: Some(50) });
            }
            send_progress(&mut tx, Progress::Verifying);
            send_progress(&mut tx, Progress::Installing);
            send_progress(&mut tx, Progress::Restarting);
        });
        // Read only after the sender is stuck on a full channel.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let got: Vec<UpdateMsg> =
            cosmic::iced::futures::executor::block_on(cosmic::iced::futures::StreamExt::collect(rx));
        sender.join().unwrap();
        let tail: Vec<&Progress> = got
            .iter()
            .filter_map(|m| match m {
                UpdateMsg::Progress(p) if !matches!(p, Progress::Downloading { .. }) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(
            tail,
            [&Progress::Verifying, &Progress::Installing, &Progress::Restarting]
        );
    }

    fn base_status() -> Status {
        Status {
            current: "0.3.0".into(),
            latest: None,
            skipped: None,
            compat: Compat {
                state: CompatState::Ok,
                ..Default::default()
            },
            mode: InstallMode::AppImage,
            checked_at: None,
            action: Action::None,
            error: None,
        }
    }

    #[test]
    fn header_button_hidden_when_ok_and_up_to_date() {
        let labels = UpdateLabels::default();
        let st = base_status();
        assert!(header_button(&st, false, &labels, |m| m).is_none());

        let mut unk = base_status();
        unk.compat.state = CompatState::Unknown;
        assert!(header_button(&unk, false, &labels, |m| m).is_none());
    }

    #[test]
    fn header_button_shown_for_update_needed_and_note() {
        let labels = UpdateLabels::default();

        let mut avail = base_status();
        avail.latest = Some(Release {
            version: "0.3.1".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into(),
            assets: Vec::new(),
        });
        avail.action = Action::UpdateNow;
        assert!(header_button(&avail, false, &labels, |m| m).is_some());

        let mut needed = base_status();
        needed.compat.state = CompatState::UpdateNeeded;
        needed.compat.missing_libs.push("libicu.so.77".into());
        assert!(header_button(&needed, false, &labels, |m| m).is_some());

        let mut note = base_status();
        note.compat.state = CompatState::Note;
        note.compat.hits.push(CompatHit {
            key: "advisory:a:clipboard".into(),
            id: "a".into(),
            source: "advisory".into(),
            status: "investigating".into(),
            severity: "warning".into(),
            fixed_in: None,
            title: "Note".into(),
            hint: "Heads up".into(),
        });
        assert!(header_button(&note, false, &labels, |m| m).is_some());

        // Exercise menu, settings section, and progress view construction without panics.
        let _ = header_menu(&avail, false, &labels, |m| m);
        let _ = settings_section(&avail, &Prefs::default(), false, &labels, |m| m);
        let _ = progress_view(
            &Progress::Downloading {
                got: 1024 * 1024,
                total: Some(4 * 1024 * 1024),
            },
            &labels,
            |m| m,
        );
        let _ = progress_view(&Progress::Failed("boom".into()), &labels, |m| m);
    }

    #[test]
    fn skipped_version_hides_badge_and_checked_at_formats_cleanly() {
        let labels = UpdateLabels::default();

        // Skipped version hides update badge when compat is Ok.
        let mut skipped = base_status();
        skipped.latest = Some(Release {
            version: "0.3.1".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into(),
            assets: Vec::new(),
        });
        skipped.skipped = Some("0.3.1".into());
        assert!(!skipped.has_update());
        assert!(badge_summary(&skipped, &labels).is_none());
        assert!(header_button(&skipped, false, &labels, |m| m).is_none());

        // Newer version after skipped version re-enables badge.
        skipped.latest = Some(Release {
            version: "0.3.2".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.2".into(),
            assets: Vec::new(),
        });
        assert!(skipped.has_update());
        assert!(badge_summary(&skipped, &labels).is_some());

        // Compat UpdateNeeded still shows warning badge even if latest was skipped.
        skipped.skipped = Some("0.3.2".into());
        skipped.compat.state = CompatState::UpdateNeeded;
        skipped.compat.missing_libs.push("libicu.so.77".into());
        let (tone, _, _, _) = badge_summary(&skipped, &labels).unwrap();
        assert_eq!(tone, Tone::Warning);

        // Action::ViaSettings constructs both menu and settings section cleanly.
        let mut via = base_status();
        via.mode = InstallMode::UserTarball;
        via.action = Action::ViaSettings;
        via.checked_at = Some("2026-12-07T14:18:11Z".into());
        let _ = header_menu(&via, false, &labels, |m| m);
        let _ = settings_section(&via, &Prefs::default(), false, &labels, |m| m);
        assert!(matches!(UpdateMsg::UpdateViaSettings, UpdateMsg::UpdateViaSettings));

        // format_checked_at renders YYYY-MM-DD HH:MM without T/Z/seconds.
        let formatted = format_checked_at("2026-12-07T14:18:11Z");
        assert_eq!(formatted.len(), 16, "expected YYYY-MM-DD HH:MM, got {formatted}");
        assert!(!formatted.contains('T'));
        assert!(!formatted.contains('Z'));
        assert_eq!(&formatted[4..5], "-");
        assert_eq!(&formatted[7..8], "-");
        assert_eq!(&formatted[10..11], " ");
        assert_eq!(&formatted[13..14], ":");
    }
}
