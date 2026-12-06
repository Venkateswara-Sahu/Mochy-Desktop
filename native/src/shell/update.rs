// the app's own updates, a quiet check at start, a popup when there's something newer, and the updates card in settings

use super::alert::{Alert, AlertAction};
use super::settings::{action_pill, card_group, light_badge, row_divider, section_title, toggle_row};
use super::settings_prefs::{auto_update_check, pref_bool, set_pref};
use super::Shell;
use crate::backend::UpdateNews;
use crate::theme::{bold, font, TEXT, TEXT_SECONDARY};
use crate::ui::{col, id, row, text, El, Ui};
use mochy_core::updater::{Prepared, Release};
use serde_json::json;

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
pub(crate) struct UpdateState {
    // the start-up check runs once, after settings arrive
    started: bool,
    checking: bool,
    available: Option<Release>,
    progress: Option<f32>,
    ready: Option<Prepared>,
    note: Option<String>,
}

impl Shell {
    // asks github for anything newer, and a manual check says so even when there's nothing
    pub(crate) fn check_update(&mut self, manual: bool) {
        if self.update.checking {
            return;
        }
        self.update.checking = true;
        self.update.note = manual.then(|| "Checking...".to_string());
        let previews = pref_bool(&self.settings, &["updates", "previews"], false);
        self.backend.check_update(previews, manual);
    }

    // the first settings to arrive start the quiet check, if people want one
    pub(crate) fn maybe_check_update(&mut self) {
        if !self.update.started {
            self.update.started = true;
            mochy_core::updater::tidy();
            if auto_update_check(&self.settings) {
                self.check_update(false);
            }
        }
    }

    pub(crate) fn accept_update(&mut self, news: UpdateNews) {
        match news {
            UpdateNews::Available(release) => {
                self.update.checking = false;
                self.update.note = None;
                let notes: String = release.notes.lines().filter(|l| !l.trim().is_empty()).take(4).collect::<Vec<_>>().join("\n");
                let message = if notes.is_empty() { format!("Mochy {} is ready to download. You're on {VERSION}.", release.version) } else { notes };
                self.alert = Some(Alert::news(format!("Mochy {} is here", release.version), message, vec![AlertAction::UpdateLater, AlertAction::InstallUpdate]));
                self.update.available = Some(release);
            }
            UpdateNews::UpToDate { manual } => {
                self.update.checking = false;
                self.update.note = manual.then(|| format!("You're on the newest version, {VERSION}."));
            }
            UpdateNews::CheckFailed { message, manual } => {
                self.update.checking = false;
                self.update.note = manual.then_some(message);
            }
            UpdateNews::Progress(p) => self.update.progress = Some(p),
            UpdateNews::Ready(prepared) => {
                self.update.progress = None;
                self.update.ready = Some(prepared);
                self.install_update();
            }
            UpdateNews::Failed(message) => {
                self.update.progress = None;
                self.update.note = Some(message.clone());
                self.alert = Some(Alert::problem("The update didn't finish", message, vec![AlertAction::Dismiss]));
            }
        }
    }

    // downloads the update, then puts it in place and restarts into it
    pub(crate) fn install_update(&mut self) {
        if let Some(prepared) = self.update.ready.take() {
            match mochy_core::updater::install(&prepared) {
                Ok(()) => self.window_request = Some(super::WindowRequest::Quit),
                Err(message) => {
                    self.update.note = Some(message.clone());
                    self.alert = Some(Alert::problem("The update needs a hand", message, vec![AlertAction::Dismiss]));
                }
            }
            return;
        }
        if self.update.progress.is_some() {
            return;
        }
        let Some(release) = self.update.available.clone() else {
            self.check_update(true);
            return;
        };
        if release.asset_url.is_none() {
            let _ = mochy_core::integrations::open_in_browser(&release.page);
            self.toast("There's no download for this computer yet, so the release page is open in your browser.".into());
            return;
        }
        self.update.progress = Some(0.0);
        self.toast(format!("Downloading Mochy {}...", release.version));
        self.backend.download_update(release);
    }
}

// the updates card in settings, advanced
pub(super) fn section<'a>(shell: &mut Shell, ui: &mut Ui, dirty: &mut bool) -> El<'a> {
    if ui.clicked(id("upd-check")) {
        if shell.update.available.is_some() {
            shell.install_update();
        } else {
            shell.check_update(true);
        }
    }
    let auto = auto_update_check(&shell.settings);
    let previews = pref_bool(&shell.settings, &["updates", "previews"], false);
    let (r_auto, f_auto) = toggle_row(ui, id("upd-auto"), Some("update"), "Check automatically", auto);
    let (r_prev, f_prev) = toggle_row(ui, id("upd-previews"), Some("flask"), "Include previews", previews);
    if f_auto {
        set_pref(&mut shell.settings, &["updates", "autoCheck"], json!(!auto));
        *dirty = true;
    }
    if f_prev {
        set_pref(&mut shell.settings, &["updates", "previews"], json!(!previews));
        *dirty = true;
    }
    let state = &shell.update;
    let (line, button) = match (&state.available, state.progress) {
        (_, Some(p)) => (format!("Downloading... {}%", (p * 100.0).round() as i32), "Downloading"),
        (Some(r), None) => (format!("Mochy {} is ready to download", r.version), "Update now"),
        (None, None) if state.checking => ("Checking...".to_string(), "Checking"),
        (None, None) => (state.note.clone().unwrap_or_else(|| format!("You're on version {VERSION}")), "Check now"),
    };
    let head = row()
        .w_full()
        .px(14.0)
        .py(12.0)
        .gap(12.0)
        .align_center()
        .child(light_badge("mochy"))
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(text(format!("Mochy {VERSION}"), bold(14.0, TEXT))).child(text(line, font(12.5, TEXT_SECONDARY).lines(2))))
        .child(action_pill(ui, id("upd-check"), button, false, shell.update.available.is_some()));
    col()
        .w_full()
        .child(section_title("Updates"))
        .child(card_group().child(head).child(row_divider()).child(r_auto).child(row_divider()).child(r_prev))
}
