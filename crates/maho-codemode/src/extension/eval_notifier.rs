use crate::tool::detached_cell_notification::EvalDetachedCellNotification;
use maho_ext_api::{
    CustomMessage, DeliverAs, ExtensionApi, ExtensionContext, ExtensionFailure, ExtensionMode,
    SendMessageOptions, ToolContent,
};
use std::collections::HashSet;

pub const EVAL_NOTIFICATION_CUSTOM_TYPE: &str = "senpi-codemode:notification";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvalNotifyMode {
    Wake,
    NextTurn,
    Off,
}

#[derive(Default)]
pub struct EvalNotifier {
    notified: HashSet<String>,
}

impl EvalNotifier {
    pub fn reset(&mut self) {
        self.notified.clear();
    }

    pub fn notification_message(
        &mut self,
        cells: &[EvalDetachedCellNotification],
        mode: EvalNotifyMode,
        context: Option<(ExtensionMode, bool)>,
    ) -> Option<(CustomMessage, SendMessageOptions)> {
        if mode == EvalNotifyMode::Off {
            return None;
        }
        let (context_mode, has_model) = context?;
        if matches!(context_mode, ExtensionMode::Print | ExtensionMode::Json) || !has_model {
            return None;
        }
        let pending: Vec<_> = cells
            .iter()
            .filter(|cell| !self.notified.contains(&cell.cell_id))
            .collect();
        if pending.is_empty() {
            return None;
        }
        for cell in &pending {
            self.notified.insert(cell.cell_id.clone());
        }
        Some((
            CustomMessage {
                custom_type: EVAL_NOTIFICATION_CUSTOM_TYPE.into(),
                content: notification_content(&pending),
                display: false,
                details: None,
            },
            SendMessageOptions {
                trigger_turn: true,
                deliver_as: Some(if mode == EvalNotifyMode::Wake {
                    DeliverAs::Steer
                } else {
                    DeliverAs::FollowUp
                }),
            },
        ))
    }

    pub fn notify(
        &mut self,
        api: &ExtensionApi,
        context: Option<&ExtensionContext>,
        mode: EvalNotifyMode,
        cells: &[EvalDetachedCellNotification],
    ) -> Result<(), ExtensionFailure> {
        if let Some((message, options)) = self.notification_message(
            cells,
            mode,
            context.map(|ctx| (ctx.mode, ctx.model.is_some())),
        ) {
            api.send_message(message, options)?;
        }
        Ok(())
    }

    /// Cells the session's last process left without an end (senpi#10052). They wake the session as
    /// a completion does; a print or JSON run reads them with its own prompt. False when nothing
    /// was sent because no model could read it yet.
    pub fn notify_lost(
        &mut self,
        api: &ExtensionApi,
        context: Option<&ExtensionContext>,
        cells: &[EvalDetachedCellNotification],
    ) -> Result<bool, ExtensionFailure> {
        let Some(context) = context else {
            return Ok(false);
        };
        if context.model.is_none() {
            return Ok(false);
        }
        for cell in cells {
            self.notified.insert(cell.cell_id.clone());
        }
        let quiet = matches!(context.mode, ExtensionMode::Print | ExtensionMode::Json);
        let pending: Vec<&EvalDetachedCellNotification> = cells.iter().collect();
        api.send_message(
            CustomMessage {
                custom_type: EVAL_NOTIFICATION_CUSTOM_TYPE.into(),
                content: notification_content(&pending),
                display: false,
                details: None,
            },
            SendMessageOptions {
                trigger_turn: !quiet,
                deliver_as: Some(if quiet {
                    DeliverAs::NextTurn
                } else {
                    DeliverAs::Steer
                }),
            },
        )?;
        Ok(true)
    }
}

fn notification_content(cells: &[&EvalDetachedCellNotification]) -> Vec<ToolContent> {
    let text = cells
        .iter()
        .map(|cell| cell.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let images = cells
        .iter()
        .flat_map(|cell| cell.images.iter())
        .map(|image| ToolContent::Image {
            data: image.data.clone(),
            mime_type: image.mime_type.clone(),
        });
    std::iter::once(ToolContent::text(text))
        .chain(images)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::image_resize::EvalImageContent;

    #[test]
    fn notification_includes_images_after_combined_text() {
        let cells = [EvalDetachedCellNotification {
            cell_id: "c".into(),
            content: "done".into(),
            images: vec![EvalImageContent {
                data: "aGVsbG8=".into(),
                mime_type: "image/png".into(),
            }],
        }];
        let content = notification_content(&[&cells[0]]);
        assert!(
            matches!(content.as_slice(), [ToolContent::Text { text, .. }, ToolContent::Image { data, mime_type }] if text == "done" && data == "aGVsbG8=" && mime_type == "image/png")
        );
    }
}
