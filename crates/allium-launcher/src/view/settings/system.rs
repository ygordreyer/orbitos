use std::collections::VecDeque;

use anyhow::Result;
use async_trait::async_trait;
use common::command::Command;
use common::geom::{Alignment, Point, Rect};
use common::locale::Locale;
use common::platform::{DefaultPlatform, Key, KeyEvent, Platform};
use common::resources::Resources;
use common::stylesheet::Stylesheet;
use common::view::{ButtonHint, ButtonHints, Label, SettingsList, View};
use tokio::sync::mpsc::Sender;

use crate::view::settings::{ChildState, SettingsChild};

use crate::ota::{self, Catalog, Event, Offer, UpdateChannel, UpdateSettings};

enum Action {
    Info,
    Channel,
    Check,
    Install(Box<Offer>),
    Back(String),
}

struct Row {
    title: String,
    value: String,
    action: Action,
}

impl Row {
    fn new(title: impl Into<String>, value: impl Into<String>, action: Action) -> Self {
        Self {
            title: title.into(),
            value: value.into(),
            action,
        }
    }

    fn info(title: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(title, value, Action::Info)
    }
}

pub struct SystemUpdate {
    rect: Rect,
    list: SettingsList,
    button_hints: ButtonHints<String>,
    settings: UpdateSettings,
    installed: String,
    undone: Option<String>,
    catalog: Catalog,
    rows: Vec<Row>,
    confirmation: Option<Action>,
    events: Option<tokio::sync::mpsc::UnboundedReceiver<Event>>,
    status: String,
    dirty: bool,
}

fn value_label(value: String) -> Box<dyn View> {
    Box::new(Label::new(Point::zero(), value, Alignment::Right, None))
}

impl SystemUpdate {
    pub fn new(rect: Rect, res: Resources, state: Option<ChildState>) -> Self {
        let Rect { x, y, w, .. } = rect;
        let locale = res.get::<Locale>();
        let styles = res.get::<Stylesheet>();
        let mut button_hints = ButtonHints::new(
            res.clone(),
            vec![],
            vec![
                ButtonHint::new(
                    res.clone(),
                    Point::zero(),
                    Key::A,
                    locale.t("button-select"),
                    Alignment::Right,
                ),
                ButtonHint::new(
                    res.clone(),
                    Point::zero(),
                    Key::B,
                    locale.t("button-back"),
                    Alignment::Right,
                ),
            ],
        );
        let height = (button_hints.bounding_box(&styles).y - y) as u32;
        let list = SettingsList::new(
            res.clone(),
            Rect::new(
                x + styles.ui.margin_x,
                y,
                w - styles.ui.margin_x as u32 * 2,
                height,
            ),
            vec![],
            vec![],
            styles.ui.ui_font.size + styles.ui.padding_y as u32,
        );
        drop(styles);
        drop(locale);
        let mut page = Self {
            rect,
            list,
            button_hints,
            settings: UpdateSettings::load().unwrap_or_default(),
            installed: ota::installed(),
            undone: ota::undone(),
            catalog: Catalog::default(),
            rows: vec![],
            confirmation: None,
            events: None,
            status: "Press A".into(),
            dirty: true,
        };
        page.refresh(state.map_or(2, |s| s.selected));
        page
    }

    fn refresh(&mut self, selected: usize) {
        let mut rows = vec![];
        if let Some(action) = self.confirmation.as_ref() {
            match action {
                Action::Install(offer) => {
                    rows.push(Row::info(
                        format!("Install {}?", offer.name),
                        &offer.version,
                    ));
                    rows.push(Row::info(
                        "Download",
                        format!("{:.1} MB", offer.asset.size as f64 / 1048576.0),
                    ));
                    if let Some(core) = &offer.emulator {
                        if core.states_compatible {
                            rows.push(Row::info("Old states", "Compatible"));
                        } else {
                            rows.push(Row::info("Saved states", "Set aside"));
                            rows.push(Row::info("In-game saves", "Kept"));
                        }
                    }
                    for line in offer
                        .notes
                        .split_whitespace()
                        .take(24)
                        .collect::<Vec<_>>()
                        .chunks(5)
                    {
                        rows.push(Row::info(line.join(" "), ""));
                    }
                    if let Some(core) = &offer.emulator {
                        rows.push(Row::info("License", &core.license));
                        rows.push(Row::info("Source", &core.source_url));
                    }
                    rows.push(Row::info("Install and restart", "Press A"));
                }
                Action::Back(name) => {
                    rows.push(Row::info(
                        "Restore previous version?",
                        ota::previous(name).unwrap_or_default(),
                    ));
                    if name != "orbitos" {
                        rows.push(Row::info("Back up new saves first", "Yes"));
                    }
                    rows.push(Row::info("Restore and restart", "Press A"));
                }
                _ => unreachable!(),
            }
        } else {
            let locale = self.list.resources().get::<Locale>();
            rows.push(Row::info(
                locale.t("settings-about-version"),
                &self.installed,
            ));
            rows.push(Row::new(
                "Channel",
                if self.settings.channel == UpdateChannel::Stable {
                    "Stable"
                } else {
                    "Beta"
                },
                Action::Channel,
            ));
            let check = locale.t("settings-update-check");
            rows.push(Row::new(check, &self.status, Action::Check));
            if let Some(undone) = &self.undone {
                rows.push(Row::info("Last update undone", undone));
            }
            if let Some(offer) = &self.catalog.os {
                rows.push(Row::new(
                    "Install OrbitOS",
                    &offer.version,
                    Action::Install(offer.clone()),
                ));
            }
            if let Some(version) = ota::previous("orbitos") {
                rows.push(Row::new(
                    format!("Go back to {version}"),
                    "OrbitOS",
                    Action::Back("orbitos".into()),
                ));
            }
            for offer in &self.catalog.cores {
                if offer.current {
                    rows.push(Row::info(&offer.name, format!("{} current", offer.version)));
                } else {
                    rows.push(Row::new(
                        &offer.name,
                        format!("{} to {}", offer.installed, offer.version),
                        Action::Install(Box::new(offer.clone())),
                    ));
                }
            }
            for (id, version) in ota::emulator_history() {
                rows.push(Row::new(
                    format!("Go back to {version}"),
                    &id,
                    Action::Back(id.clone()),
                ));
            }
            if self.catalog.catalog_error {
                rows.push(Row::info("Emulators", "List unavailable"));
            }
        }
        self.rows = rows;
        self.render_rows(selected);
    }

    fn render_rows(&mut self, selected: usize) {
        if self.list.selected() != 0 {
            self.list.select(0);
        }
        self.list.set_items(
            self.rows.iter().map(|r| r.title.clone()).collect(),
            self.rows
                .iter()
                .map(|r| value_label(r.value.clone()))
                .collect(),
        );
        self.list.select(selected);
        self.set_should_draw();
        self.dirty = true;
    }

    fn status(&mut self, message: impl Into<String>) {
        self.status = message.into();
        self.rows[2].value = self.status.clone();
        self.list.set_right(2, value_label(self.status.clone()));
        self.list.set_should_draw();
        self.dirty = true;
    }

    fn start(&mut self, action: Action) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.events = Some(rx);
        let current = self.installed.clone();
        let channel = self.settings.channel;
        self.status(match &action {
            Action::Check => "Checking...",
            Action::Install(_) => "Downloading...",
            Action::Back(_) => "Restoring...",
            _ => unreachable!(),
        });
        tokio::spawn(async move {
            let result = match action {
                Action::Check => ota::check(channel, current).await.map(Event::Checked),
                Action::Install(offer) => {
                    ota::install(*offer, &tx).await.map(|_| Event::Restarting)
                }
                Action::Back(name) => ota::go_back(name).await.map(|_| Event::Restarting),
                _ => unreachable!(),
            };
            let _ = tx.send(result.unwrap_or_else(|e| {
                log::warn!("Update: {e:#}");
                Event::Error(e.to_string())
            }));
        });
    }

    fn press(&mut self) {
        if let Some(action) = self.confirmation.take() {
            self.refresh(2);
            self.start(action);
            return;
        }
        match &self.rows[self.list.selected()].action {
            Action::Info => {
                self.list.select(2);
                self.list.set_should_draw();
            }
            Action::Channel => {
                let previous = self.settings.channel;
                self.settings.channel = match self.settings.channel {
                    UpdateChannel::Stable => UpdateChannel::Beta,
                    UpdateChannel::Beta => UpdateChannel::Stable,
                };
                self.catalog = Catalog::default();
                self.status = if self.settings.save().is_ok() {
                    "Press A"
                } else {
                    self.settings.channel = previous;
                    "Save failed"
                }
                .into();
                self.refresh(1);
            }
            Action::Check => {
                self.catalog = Catalog::default();
                self.refresh(2);
                self.start(Action::Check);
            }
            Action::Install(offer) => {
                self.confirmation = Some(Action::Install(offer.clone()));
                self.refresh(0);
            }
            Action::Back(name) => {
                self.confirmation = Some(Action::Back(name.clone()));
                self.refresh(0);
            }
        }
    }

    fn receive(&mut self, event: Event) {
        match event {
            Event::Progress(progress) => self.status(format!("{:.0}%", progress.percentage())),
            Event::Installing => self.status("Installing..."),
            Event::Checked(catalog) => {
                let available = catalog.os.is_some() || catalog.cores.iter().any(|o| !o.current);
                self.status = if available { "Available" } else { "Up to date" }.into();
                self.catalog = catalog;
                self.events = None;
                self.refresh(2);
                if available
                    && let Some(index) = self
                        .rows
                        .iter()
                        .position(|row| matches!(&row.action, Action::Install(_)))
                {
                    self.list.select(index);
                }
            }
            Event::Restarting => {
                self.events = None;
                self.status("Restarting...");
                if let Err(e) = ota::restart() {
                    log::error!("Restart failed: {e}");
                    self.status("Restart required");
                }
            }
            Event::Error(error) => {
                self.events = None;
                self.list.select(2);
                self.status("Failed");
                self.rows.truncate(3 + usize::from(self.undone.is_some()));
                for words in error
                    .split_whitespace()
                    .take(24)
                    .collect::<Vec<_>>()
                    .chunks(4)
                {
                    self.rows.push(Row::info(words.join(" "), ""));
                }
                self.render_rows(2);
            }
        }
    }
}

#[async_trait(?Send)]
impl View for SystemUpdate {
    fn update(&mut self, dt: std::time::Duration) {
        self.list.update(dt);
        self.button_hints.update(dt);
        while let Some(rx) = self.events.as_mut() {
            match rx.try_recv() {
                Ok(event) => self.receive(event),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(_) => self.receive(Event::Error("Update stopped".into())),
            }
        }
    }

    fn draw(
        &mut self,
        display: &mut <DefaultPlatform as Platform>::Display,
        styles: &Stylesheet,
    ) -> Result<bool> {
        let mut drawn = false;

        drawn |= self.list.should_draw() && self.list.draw(display, styles)?;
        drawn |= self.button_hints.should_draw() && self.button_hints.draw(display, styles)?;

        Ok(drawn)
    }

    fn should_draw(&self) -> bool {
        self.list.should_draw() || self.button_hints.should_draw()
    }

    fn set_should_draw(&mut self) {
        self.list.set_should_draw();
        self.button_hints.set_should_draw();
    }

    async fn handle_key_event(
        &mut self,
        event: KeyEvent,
        commands: Sender<Command>,
        bubble: &mut VecDeque<Command>,
    ) -> Result<bool> {
        if self.events.is_some() {
            if matches!(event, KeyEvent::Pressed(Key::B)) && self.status == "Checking..." {
                self.events = None;
                self.status("Cancelled");
            }
            return Ok(true);
        }
        match event {
            KeyEvent::Pressed(Key::A) => {
                self.press();
                return Ok(true);
            }
            KeyEvent::Pressed(Key::B) if self.confirmation.is_some() => {
                self.confirmation = None;
                self.refresh(2);
                return Ok(true);
            }
            _ => {}
        }
        if self.list.selected() == 1
            && matches!(event, KeyEvent::Pressed(Key::Left | Key::Right))
            && self.confirmation.is_none()
        {
            self.press();
            return Ok(true);
        }
        if self.list.handle_key_event(event, commands, bubble).await? {
            return Ok(true);
        }

        match event {
            KeyEvent::Pressed(Key::B) => {
                bubble.push_back(Command::CloseView);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn children(&self) -> Vec<&dyn View> {
        vec![&self.list, &self.button_hints]
    }

    fn children_mut(&mut self) -> Vec<&mut dyn View> {
        vec![&mut self.list, &mut self.button_hints]
    }

    fn bounding_box(&mut self, _styles: &Stylesheet) -> Rect {
        self.rect
    }

    fn set_position(&mut self, _point: Point) {
        // Settings pages use the full tab rectangle.
    }
}

impl SettingsChild for SystemUpdate {
    fn update_changed(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn clear_theme(&mut self) -> Result<()> {
        self.list.set_visible_count_override(None)
    }
    fn theme_models(
        &mut self,
        handle: &common::theme::ThemeHandle,
    ) -> Result<Option<Vec<common::theme::frame::FrameInputs>>> {
        Ok(Some(super::page_models(
            &mut self.list,
            handle,
            "settings-system-update-menu",
        )?))
    }

    fn save(&self) -> ChildState {
        ChildState {
            selected: self.list.selected(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn update_page_feedback_and_confirmation_work_without_a_network() {
        use crate::ota::GitHubAsset;
        let mut map = type_map::TypeMap::new();
        map.insert(Stylesheet::load().unwrap());
        map.insert(Locale::new("en-US"));
        map.insert(common::geom::Size { w: 640, h: 480 });
        map.insert(None::<common::theme::ThemeHandle>);
        let mut page = SystemUpdate::new(Rect::new(0, 0, 640, 480), Resources::new(map), None);
        assert_eq!(page.list.selected(), 2);
        assert_eq!(page.list.left(2), "Check for updates");
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut bubble = VecDeque::new();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        page.events = Some(receiver);
        page.status("Checking...");
        assert_eq!(page.list.right(2).theme_value(), "Checking...");
        sender
            .send(Event::Progress(ota::DownloadProgress {
                downloaded: 5,
                total: 10,
            }))
            .ok()
            .unwrap();
        page.update(std::time::Duration::ZERO);
        assert_eq!(page.list.right(2).theme_value(), "50%");
        sender
            .send(Event::Error("Check Wi-Fi and try again".into()))
            .ok()
            .unwrap();
        page.update(std::time::Duration::ZERO);
        assert_eq!(page.list.right(2).theme_value(), "Failed");
        assert!(page.list.left(3).contains("Wi-Fi"));
        page.receive(Event::Checked(Catalog {
            os: Some(Box::new(Offer {
                name: "OrbitOS".into(),
                installed: "1.0.0".into(),
                current: false,
                version: "v2.0.0".into(),
                notes: "Faster boot".into(),
                emulator: None,
                asset: GitHubAsset {
                    name: "orbitos-update.zip".into(),
                    browser_download_url: String::new(),
                    digest: None,
                    size: 1048576,
                },
            })),
            ..Catalog::default()
        }));
        page.handle_key_event(KeyEvent::Pressed(Key::A), tx.clone(), &mut bubble)
            .await
            .unwrap();
        assert_eq!(page.list.right(0).theme_value(), "v2.0.0");
        assert_eq!(page.list.right(1).theme_value(), "1.0 MB");
        assert_eq!(page.list.left(2), "Faster boot");
        let mut offer = page.catalog.os.clone().unwrap();
        let mut core: ota::Emulator = serde_json::from_str(
            r#"{
            "core":"demo","name":"Demo","version":"2","sha256":"","asset":"demo.zip",
            "state_dirs":["Demo"],"license":"MIT","source_url":"","notes":""
        }"#,
        )
        .unwrap();
        assert!(core.states_compatible);
        for compatible in [true, false] {
            core.states_compatible = compatible;
            let mut command = std::process::Command::new("sh");
            core.configure(&mut command);
            let flag = command
                .get_envs()
                .find(|(key, _)| *key == "STATES_COMPATIBLE")
                .unwrap();
            assert_eq!(flag.1.unwrap(), if compatible { "1" } else { "0" });
        }
        offer.emulator = Some(core);
        page.confirmation = Some(Action::Install(offer));
        page.refresh(0);
        assert_eq!(page.list.left(2), "Saved states");
        assert_eq!(page.list.right(2).theme_value(), "Set aside");
        assert_eq!(page.list.left(3), "In-game saves");
        assert_eq!(page.list.right(3).theme_value(), "Kept");
        page.undone = Some("demo 2.0.0 to 1.0.0".into());
        page.handle_key_event(KeyEvent::Pressed(Key::B), tx, &mut bubble)
            .await
            .unwrap();
        assert_eq!(page.list.left(2), "Check for updates");
        page.receive(Event::Error("Check Wi-Fi".into()));
        assert!(page.rows.iter().any(|r| r.title == "Last update undone"
            && r.value == "demo 2.0.0 to 1.0.0"));
    }
}
