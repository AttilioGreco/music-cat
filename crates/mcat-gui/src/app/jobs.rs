use eframe::egui::{self, ProgressBar, RichText, ScrollArea, Ui};

use super::{App, View, albums::page_title, duplicates::destructive_confirmation_buttons};
use crate::{
    mpd::{Action, TagBatchAction},
    theme,
};

pub(super) struct UndoConfirmation {
    batch: u64,
    focus_cancel: bool,
}

impl App {
    pub(super) fn tag_queue_page(&mut self, ui: &mut Ui) {
        page_title(ui, View::TagQueue.title());
        if !self.model.can_list_tag_queue {
            if self.model.connected {
                ui.label("This server does not support the tag queue.");
            }
            return;
        }
        let Some(queue) = &self.model.tag_queue else {
            ui.label("Loading tag queue…");
            return;
        };
        if queue.waiting {
            let message = match queue.wait_seconds {
                Some(seconds) => format!("Waiting for MusicBrainz ({seconds} s)"),
                None => "Waiting for MusicBrainz".into(),
            };
            ui.label(message);
        }
        if queue.batches.is_empty() {
            ui.label("No albums in the tag queue.");
            return;
        }
        ui.add_space(theme::PLAYER_GAP);
        let mut requested = None;
        ScrollArea::vertical().id_salt("tag-queue").show(ui, |ui| {
            for batch in &queue.batches {
                ui.push_id(batch.id, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let label = if batch.label.is_empty() {
                            format!("Batch {}", batch.id)
                        } else {
                            batch.label.clone()
                        };
                        ui.label(theme::semibold(label));
                        ui.label(RichText::new(&batch.status).color(theme::SECONDARY));
                        for (action, label) in [
                            (TagBatchAction::Stop, "Stop"),
                            (TagBatchAction::Resume, "Resume"),
                            (TagBatchAction::Undo, "Undo"),
                        ] {
                            if self.model.tag_batch_actions.allows(action, &batch.status)
                                && ui.button(label).clicked()
                            {
                                requested = Some((action, batch.id));
                            }
                        }
                    });
                });
                let done = batch.written + batch.unchanged + batch.review + batch.failed + batch.skipped;
                let total = done + batch.queued + batch.running;
                let fraction = if total == 0 {
                    0.0
                } else {
                    done as f32 / total as f32
                };
                ui.scope(|ui| {
                    ui.visuals_mut().extreme_bg_color = theme::SURFACE;
                    ui.add(ProgressBar::new(fraction).desired_height(6.0));
                });
                ui.label(format!(
                    "{done} of {total} done · {} queued · {} running · {} written · {} unchanged · {} for review · {} failed · {} skipped",
                    batch.queued, batch.running, batch.written, batch.unchanged, batch.review, batch.failed, batch.skipped
                ));
                if let Some((artist, album)) = &batch.current {
                    let title = match (artist.is_empty(), album.is_empty()) {
                        (true, _) => album.clone(),
                        (_, true) => artist.clone(),
                        _ => format!("{artist} — {album}"),
                    };
                    if !title.is_empty() {
                        ui.label(format!("Processing {title}"));
                    }
                }
                if let Some(remaining) = batch.undo_remaining {
                    ui.label(format!("Undo in progress · {remaining} remaining"));
                }
                ui.add_space(theme::SECTION_GAP);
            }
        });
        match requested {
            Some((TagBatchAction::Undo, batch)) => {
                self.tag_batch_undo = Some(UndoConfirmation {
                    batch,
                    focus_cancel: true,
                });
            }
            Some((action, batch)) => self.dispatch(Action::ChangeTagBatch(action, batch)),
            None => {}
        }
    }

    pub(super) fn tag_batch_undo_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.tag_batch_undo else {
            return;
        };
        let batch = self
            .model
            .tag_queue
            .as_ref()
            .and_then(|queue| queue.batches.iter().find(|batch| batch.id == dialog.batch));
        let Some(batch) = batch.filter(|batch| {
            self.model
                .tag_batch_actions
                .allows(TagBatchAction::Undo, &batch.status)
        }) else {
            self.tag_batch_undo = None;
            return;
        };
        let modal = egui::Modal::new(egui::Id::unique("tag-batch-undo"))
            .frame(theme::dialog_frame(&ctx.global_style()));
        let response = modal.show(ctx, |ui| {
            ui.set_width(theme::DIALOG_WIDTH);
            ui.label(theme::bold(format!("Undo batch {}?", batch.id)).size(theme::DIALOG_TITLE_SIZE));
            ui.add_space(theme::PLAYER_GAP);
            let albums = if batch.written == 1 { "album" } else { "albums" };
            ui.label(format!(
                "This batch wrote tags for {} {albums}. Undo restores the previous tags and moves any covers downloaded by this batch to the trash.",
                batch.written
            ));
            destructive_confirmation_buttons(ui, &mut dialog.focus_cancel, "Undo batch", true)
        });
        let (accepted, cancelled) = response.inner;
        if cancelled || response.should_close() {
            self.tag_batch_undo = None;
        } else if accepted {
            let id = batch.id;
            self.tag_batch_undo = None;
            self.dispatch(Action::ChangeTagBatch(TagBatchAction::Undo, id));
        }
    }
}
