//! Chat tab: talk to the local LLM that can drive the app.
//!
//! The transcript lives in `AppState.chat` (so it survives tab switches)
//! and is mirrored, append-only, to `data/logs/chat.log` (plain text with
//! timestamps) — the in-memory transcript is the source of truth.
//!
//! Bubble types: user (right, green tint), assistant (left, gray),
//! action result (left, bordered card with a check/cross icon), system
//! note (centred, small) and error (left, red, with a "check Settings >
//! LLM" hint — LLM client failures show up here, never as a crash).
//!
//! The input box sends on Enter and inserts a newline on Shift+Enter;
//! Send is disabled while a turn is in flight (shown as an animated
//! "thinking..." indicator). Destructive actions (currently only
//! `delete_installation`) pause the turn and show an inline
//! "Confirm: ...? [Yes] [No]" prompt; the decision is sent to the turn
//! task, which only then executes (or skips) the action.
//!
//! Dev aid: press Alt+Shift+S to load a sample conversation covering
//! every bubble type (see [`sample_conversation`]).

use eframe::egui::{self, Color32, Margin, RichText, Ui};

use mc_manager::llm::{ChatMsg, ChatRole};

use crate::app::AppState;
use crate::theme;

/// The id of the chat input box (headless tests focus it by id).
pub const CHAT_INPUT_ID: &str = "mc-manager-chat-input";

/// Dark green fill for the user bubbles (grass).
const USER_BUBBLE: Color32 = Color32::from_rgb(0x2B, 0x47, 0x29);
/// Gray fill for the assistant bubbles.
const ASSISTANT_BUBBLE: Color32 = Color32::from_rgb(0x33, 0x36, 0x33);
/// Dark red fill for the error bubbles.
const ERROR_BUBBLE: Color32 = Color32::from_rgb(0x4A, 0x24, 0x20);
/// Bubble content width as a fraction of the pane width.
const BUBBLE_FRACTION: f32 = 0.72;

/// The reserved height of the input row (text box + hint + margin).
const INPUT_AREA_HEIGHT: f32 = 116.0;

/// Draw the Chat tab.
pub fn ui(state: &mut AppState, ui: &mut Ui) {
    super::pane_header(
        ui,
        "Chat",
        "Talk to the local LLM to manage your Minecraft installations.",
    );

    // Hidden dev trigger: Alt+Shift+S loads a sample conversation that
    // covers every bubble type (used for verification; obscure enough to
    // never hit accidentally in normal typing).
    if ui.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.alt && i.modifiers.shift) {
        state.chat = sample_conversation();
        state.chat_follow = true;
    }

    ui.horizontal(|ui| {
        let base_url = state.settings.llm.base_url.trim();
        if base_url.is_empty() {
            ui.label(
                RichText::new("No LLM server configured yet — set the URL on the Settings tab.")
                    .weak()
                    .size(12.0),
            );
        } else {
            ui.label(
                RichText::new(format!(
                    "LLM: {} (model: {})",
                    base_url, state.settings.llm.model
                ))
                .weak()
                .size(12.0),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // A turn owns the transcript while it runs (it appends the
            // model's messages), so clearing is refused mid-turn.
            let clear_enabled = !state.chat_waiting && state.chat_pending_confirm.is_none();
            let clear = theme::BlockButton::new("Clear conversation")
                .size(12.0)
                .enabled(clear_enabled)
                .show(ui);
            let clear_clicked = clear.clicked();
            clear.on_hover_text(if clear_enabled {
                "Reset the in-memory transcript (the log file keeps everything)"
            } else {
                "Finish the current turn first"
            });
            if clear_clicked && clear_enabled {
                state.clear_chat();
            }
        });
    });
    ui.add_space(6.0);

    // The message list gets the remaining height minus the reserved
    // space for the input row. (This egui build culls widgets outside
    // the clip rect, so the input row must stay on screen — a scroll
    // area that eats all the height would push it off-screen.)
    let list_height = (ui.available_height() - INPUT_AREA_HEIGHT).max(140.0);
    ui.allocate_ui(egui::vec2(ui.available_width(), list_height), |ui| {
        draw_message_list(state, ui);
    });
    ui.add_space(6.0);
    draw_input_area(state, ui);
}

// ---------------------------------------------------------------------------
// Message list
// ---------------------------------------------------------------------------

fn draw_message_list(state: &mut AppState, ui: &mut Ui) {
    let count = state.chat.len();
    let plural = if count == 1 { "" } else { "s" };
    theme::BlockPanel::new()
        .title("Conversation")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{count} message{plural}"))
                        .weak()
                        .size(12.0),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    theme::BlockCheckbox::new(&mut state.chat_follow, "Follow").show(ui);
                });
            });
            ui.add_space(8.0);
            let output = theme::blocky_scroll(
                ui,
                egui::ScrollArea::vertical().stick_to_bottom(state.chat_follow),
                |ui| {
                    if state.chat.is_empty() && !state.chat_waiting {
                        draw_empty_chat(state, ui);
                    }
                    // The transcript is iterated immutably while the draw may
                    // record a [Yes]/[No] click; the decision is applied to
                    // the state after the loop (one decision per frame).
                    let confirm_pending = state.chat_pending_confirm.is_some();
                    let mut confirm_decision: Option<bool> = None;
                    for msg in state.chat.iter() {
                        draw_message(ui, msg, confirm_pending, &mut confirm_decision);
                        ui.add_space(8.0);
                    }
                    if let Some(decision) = confirm_decision {
                        state.resolve_chat_confirm(decision);
                    }
                    // The thinking dots run while the model is generating;
                    // while a confirmation is pending the turn is waiting on
                    // the user instead.
                    if state.chat_waiting && state.chat_pending_confirm.is_none() {
                        draw_thinking(ui);
                    }
                },
            );

            // Mirror the scroll position back into the Follow checkbox (same
            // pattern as the server console): scrolling up un-follows,
            // scrolling back down re-follows.
            let at_bottom =
                output.state.offset.y + output.inner_rect.height() >= output.content_size.y - 2.0;
            let scrollable = output.content_size.y > output.inner_rect.height();
            if scrollable {
                if state.chat_follow && !at_bottom {
                    state.chat_follow = false;
                } else if !state.chat_follow && at_bottom {
                    state.chat_follow = true;
                }
            }
        });
}

/// Example prompts offered on an empty conversation (click to use).
const SUGGESTIONS: [&str; 3] = [
    "Create a new installation with the Sodium and Lithium mods",
    "Add the JEI mod to my selected installation",
    "Back up all my installations",
];

/// The empty conversation: a friendly intro plus clickable example
/// prompts that fill the input box.
fn draw_empty_chat(state: &mut AppState, ui: &mut Ui) {
    ui.add_space(24.0);
    let size = egui::vec2(40.0, 40.0);
    let offset = ((ui.available_width() - size.x) * 0.5).max(0.0);
    let (row, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), size.y),
        egui::Sense::hover(),
    );
    let icon = egui::Rect::from_min_size(row.min + egui::vec2(offset, 0.0), size);
    theme::pixel_icon(&ui.painter_at(icon), icon, theme::PixelIcon::Chat);
    ui.add_space(8.0);
    center_label(
        ui,
        "No messages yet — I can create installations, add mods, run servers and more.",
    );
    ui.add_space(4.0);
    center_label(ui, "Try one of these:");
    ui.add_space(4.0);
    for suggestion in SUGGESTIONS {
        let font_id = egui::FontId::proportional(13.0);
        let w = ui
            .ctx()
            .fonts(|f| f.layout_no_wrap(suggestion.to_owned(), font_id, Color32::WHITE))
            .size()
            .x
            + 28.0;
        let offset = ((ui.available_width() - w) * 0.5).max(0.0);
        let mut clicked = false;
        ui.horizontal(|ui| {
            ui.add_space(offset);
            let b = theme::BlockButton::new(format!("“{suggestion}”"))
                .text_color(theme::GOLD)
                .show(ui);
            clicked = b.clicked();
            b.on_hover_text("Put this prompt in the message box");
        });
        if clicked {
            state.chat_input = suggestion.to_string();
            ui.memory_mut(|m| m.request_focus(egui::Id::new(CHAT_INPUT_ID)));
        }
    }
}

/// Draw a small, horizontally centered label.
///
/// (Not `ui.horizontal_centered` — in this egui build that reserves the
/// full remaining height inside a vertical layout, which would push every
/// following message out of the scroll view.)
fn center_label(ui: &mut Ui, text: &str) {
    let font_id = egui::FontId::proportional(11.5);
    let galley = ui
        .ctx()
        .fonts(|f| f.layout_no_wrap(text.to_owned(), font_id, egui::Color32::WHITE));
    let offset = ((ui.available_width() - galley.size().x) * 0.5).max(0.0);
    ui.horizontal(|ui| {
        ui.add_space(offset);
        ui.label(RichText::new(text).weak().size(11.5));
    });
}

/// Dispatch one transcript message to its bubble type.
/// `confirm_pending` marks the (at most one) confirmation whose
/// [Yes]/[No] buttons are currently live; a click on them is recorded in
/// `confirm_decision` (applied to the state by the caller, so the
/// transcript can stay borrowed while the frame is drawn).
fn draw_message(
    ui: &mut Ui,
    msg: &ChatMsg,
    confirm_pending: bool,
    confirm_decision: &mut Option<bool>,
) {
    match msg.role {
        ChatRole::User => bubble(ui, msg, USER_BUBBLE, true),
        ChatRole::Assistant => bubble(ui, msg, ASSISTANT_BUBBLE, false),
        ChatRole::System => center_label(ui, msg.content.as_str()),
        ChatRole::Action => draw_action_card(ui, msg),
        ChatRole::Confirm => draw_confirm(ui, msg, confirm_pending, confirm_decision),
        ChatRole::Error => draw_error(ui, msg),
    }
}

/// A rounded chat bubble: user messages right-aligned (green tint),
/// assistant messages left-aligned (gray).
///
/// Rendered manually (galley + painter + `allocate_space`) rather than via a
/// horizontal scope: in this egui build, full-width horizontal scopes inside
/// a vertical scroll layout reserve the entire remaining height (see
/// [`center_label`]).
fn bubble(ui: &mut Ui, msg: &ChatMsg, fill: Color32, right: bool) {
    let max_w = (ui.available_width() * BUBBLE_FRACTION).max(140.0);
    let available = ui.available_size_before_wrap();
    // The speaker caption above the bubble.
    let caption = if right { "YOU" } else { "ASSISTANT" };
    let caption_font = theme::title_font(9.0);
    let caption_galley = ui
        .ctx()
        .fonts(|f| f.layout_no_wrap(caption.to_owned(), caption_font, theme::TEXT_WEAK));
    let caption_h = caption_galley.size().y + 3.0;

    let job = markdown_job(&msg.content, 13.5, max_w);
    let galley = ui.ctx().fonts(|f| f.layout_job(job));
    let margin = egui::vec2(12.0, 8.0);
    let bubble_size = galley.size() + margin * 2.0;
    let x = if right {
        (available.x - bubble_size.x).max(0.0)
    } else {
        0.0
    };
    let top = ui.cursor().min;
    let caption_x = if right {
        top.x + (available.x - caption_galley.size().x).max(0.0)
    } else {
        top.x
    };
    let caption_rect =
        egui::Rect::from_min_size(egui::pos2(caption_x, top.y), caption_galley.size());
    ui.painter_at(caption_rect)
        .galley(caption_rect.min, caption_galley, theme::TEXT_WEAK);
    let origin = top + egui::vec2(x, caption_h);
    let rect = egui::Rect::from_min_size(origin, bubble_size);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, fill);
    theme::bevel_edges(&painter, rect, fill, 1.35, 0.6, false);
    painter.galley(origin + margin, galley, theme::TEXT);
    ui.allocate_space(egui::vec2(
        available.x.max(bubble_size.x),
        bubble_size.y + caption_h,
    ));
}

/// Lay out chat text with light inline markdown: `**bold**` (bright
/// white), `` `code` `` (monospace on a dark chip). Other text is plain.
pub fn markdown_job(text: &str, size: f32, wrap_width: f32) -> egui::text::LayoutJob {
    use egui::text::{LayoutJob, TextFormat};
    let mut job = LayoutJob {
        wrap: egui::text::TextWrapping {
            max_width: wrap_width,
            ..Default::default()
        },
        ..Default::default()
    };
    let plain = TextFormat {
        font_id: egui::FontId::proportional(size),
        color: theme::TEXT,
        ..Default::default()
    };
    let bold = TextFormat {
        color: Color32::WHITE,
        font_id: egui::FontId::proportional(size + 0.5),
        ..plain.clone()
    };
    let code = TextFormat {
        font_id: egui::FontId::monospace(size - 1.0),
        color: theme::GOLD,
        background: theme::INPUT_BG,
        ..Default::default()
    };
    let mut rest = text;
    while !rest.is_empty() {
        let next_bold = rest.find("**");
        let next_code = rest.find('`');
        match (next_bold, next_code) {
            (Some(b), c) if c.is_none_or(|c| b < c) => {
                if let Some(end) = rest[b + 2..].find("**") {
                    job.append(&rest[..b], 0.0, plain.clone());
                    job.append(&rest[b + 2..b + 2 + end], 0.0, bold.clone());
                    rest = &rest[b + 2 + end + 2..];
                    continue;
                }
                job.append(rest, 0.0, plain.clone());
                break;
            }
            (_, Some(c)) => {
                if let Some(end) = rest[c + 1..].find('`') {
                    job.append(&rest[..c], 0.0, plain.clone());
                    job.append(&rest[c + 1..c + 1 + end], 0.0, code.clone());
                    rest = &rest[c + 1 + end + 1..];
                    continue;
                }
                job.append(rest, 0.0, plain.clone());
                break;
            }
            _ => {
                job.append(rest, 0.0, plain.clone());
                break;
            }
        }
    }
    job
}

/// `create_installation` -> `Create installation`.
pub fn humanize_action(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The error bubble: red, with the hint to check Settings > LLM.
fn draw_error(ui: &mut Ui, msg: &ChatMsg) {
    let max_w = (ui.available_width() * 0.8).max(140.0);
    let frame = egui::Frame::none()
        .fill(ERROR_BUBBLE)
        .stroke(egui::Stroke::new(1.0_f32, theme::ERROR))
        .rounding(egui::Rounding::ZERO)
        .inner_margin(Margin::symmetric(10.0, 7.0));
    frame.show(ui, |ui| {
        ui.set_max_width(max_w);
        ui.label(
            RichText::new(msg.content.as_str())
                .size(13.0)
                .color(theme::adjust_gamma(theme::ERROR, 1.25)),
        );
        ui.label(
            RichText::new("Check Settings › LLM (server URL, API key, model).")
                .weak()
                .size(11.5),
        );
    });
}

/// The action-result card: bordered, with a check/cross icon, the
/// executed action name and a one-line result summary.
fn draw_action_card(ui: &mut Ui, msg: &ChatMsg) {
    let Some(action) = msg.action.as_ref() else {
        // Defensive: an action card without a summary degrades to a
        // plain assistant-style bubble.
        bubble(ui, msg, ASSISTANT_BUBBLE, false);
        return;
    };
    let border = if action.ok {
        theme::ACCENT
    } else {
        theme::ERROR
    };
    let icon = if action.ok { "✔" } else { "✖" };
    let icon_color = if action.ok {
        theme::GREEN
    } else {
        theme::ERROR
    };
    let status = if action.ok { "succeeded" } else { "failed" };
    let max_w = (ui.available_width() * 0.8).max(140.0);
    let frame = egui::Frame::none()
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(1.5_f32, border))
        .rounding(egui::Rounding::ZERO)
        .inner_margin(Margin::symmetric(10.0, 8.0));
    frame.show(ui, |ui| {
        ui.set_max_width(max_w);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(icon).strong().size(14.0).color(icon_color));
            ui.label(
                RichText::new(format!("{} ", humanize_action(&action.name)))
                    .color(Color32::WHITE)
                    .size(13.5),
            )
            .on_hover_text(format!("Action: {}", action.name));
            ui.label(RichText::new(status).color(icon_color).size(12.0));
        });
        ui.label(RichText::new(action.result.as_str()).weak().size(12.0));
    });
}

/// The inline confirmation prompt for a destructive action:
/// `Confirm: ...? [Yes] [No]`. The buttons are live only while this
/// confirmation is the one the turn is awaiting (`confirm_pending`);
/// after the decision the prompt stays in the transcript as history
/// (the outcome follows as a system note and/or action card). A click
/// on a live button is recorded in `confirm_decision`.
fn draw_confirm(
    ui: &mut Ui,
    msg: &ChatMsg,
    confirm_pending: bool,
    confirm_decision: &mut Option<bool>,
) {
    let frame = egui::Frame::none()
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(1.5_f32, theme::GOLD))
        .rounding(egui::Rounding::ZERO)
        .inner_margin(Margin::symmetric(10.0, 8.0));
    frame.show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("⚠ ").strong().size(13.0).color(theme::GOLD));
            ui.label(RichText::new(msg.content.as_str()).strong().size(12.5));
            if confirm_pending {
                ui.add_space(6.0);
                let yes = theme::GrassButton::new("Yes").size(12.0).show(ui);
                let yes_clicked = yes.clicked();
                yes.on_hover_text("Execute the action");
                let no = theme::BlockButton::new("No").size(12.0).show(ui);
                let no_clicked = no.clicked();
                no.on_hover_text("Do not execute it");
                if yes_clicked {
                    *confirm_decision = Some(true);
                }
                if no_clicked {
                    *confirm_decision = Some(false);
                }
            }
        });
    });
}

/// The "thinking…" indicator with animated dots while a request is in
/// flight. The dots advance from the UI clock so headless tests can pin
/// them by passing a fixed time.
fn draw_thinking(ui: &mut Ui) {
    let time = ui.ctx().input(|i| i.time);
    let dots = thinking_dots(time);
    let suffix: String = ".".repeat(dots);
    ui.horizontal(|ui| {
        ui.add_space(10.0);
        ui.label(RichText::new(format!("thinking{suffix}")).weak().italics());
    });
}

/// How many dots to show at a given UI time (cycles 1 → 2 → 3 at ~3 Hz).
fn thinking_dots(time: f64) -> usize {
    ((time.max(0.0) * 3.0).floor() as usize) % 3 + 1
}

// ---------------------------------------------------------------------------
// Input area
// ---------------------------------------------------------------------------

fn draw_input_area(state: &mut AppState, ui: &mut Ui) {
    let waiting = state.chat_waiting;
    let buffer_empty = state.chat_input.trim().is_empty();
    theme::BlockPanel::new().show(ui, |ui| {
        ui.horizontal_top(|ui| {
            // Explicit column widths: the text box takes everything but
            // the Send column (a right-to-left scope here would let the
            // infinitely wide text box push the button off-screen).
            let send_w = 104.0;
            let text_w = (ui.available_width() - send_w - 12.0).max(120.0);
            ui.vertical(|ui| {
                ui.set_width(text_w);
                // `.show` (not `ui.add`) so we get the TextEditOutput with
                // the cursor range for Shift+Enter insertion.
                let output = egui::TextEdit::multiline(&mut state.chat_input)
                    .margin(crate::theme::INPUT_MARGIN)
                    .id(egui::Id::new(CHAT_INPUT_ID))
                    // We own the Enter key handling (send vs. newline)
                    // below; keep the widget from acting on it itself.
                    .return_key(None)
                    .desired_rows(2)
                    .desired_width(text_w)
                    .hint_text(
                        RichText::new("Ask me anything — e.g. “add Sodium to my survival world”")
                            .color(theme::TEXT_WEAK),
                    )
                    .show(ui);
                ui.label(
                    RichText::new("Enter to send · Shift+Enter for a new line")
                        .color(theme::TEXT_WEAK)
                        .size(11.0),
                );

                // Enter = send, Shift+Enter = newline. `key_pressed`
                // ignores extra modifiers, so the shift check is explicit
                // (and only while the box itself has focus).
                let (enter, shift) =
                    ui.input(|i| (i.key_pressed(egui::Key::Enter), i.modifiers.shift));
                if output.response.has_focus() && enter {
                    if shift {
                        insert_newline(state, output.cursor_range);
                    } else if !state.chat_input.trim().is_empty() {
                        state.send_chat();
                    }
                }
            });
            ui.vertical(|ui| {
                let enabled = !waiting && !buffer_empty;
                let send = theme::GrassButton::new("Send")
                    .size(15.0)
                    .min_width(send_w)
                    .enabled(enabled)
                    .show(ui);
                let send_clicked = send.clicked();
                let hover = if waiting {
                    "Waiting for the LLM…".to_string()
                } else if buffer_empty {
                    "Type a message first".to_string()
                } else {
                    "Send the message (Enter also sends)".to_string()
                };
                send.on_hover_text(hover);
                if send_clicked && enabled {
                    state.send_chat();
                }
            });
        });
    });
}

/// Insert a newline at the cursor (replacing any selection).
fn insert_newline(state: &mut AppState, cursor: Option<egui::text::CursorRange>) {
    let Some(range) = cursor.as_ref().map(|c| c.as_sorted_char_range()) else {
        state.chat_input.push('\n');
        return;
    };
    let mut text = state.chat_input.clone();
    text.replace_range(range, "\n");
    state.chat_input = text;
}

// ---------------------------------------------------------------------------
// Sample conversation (dev aid + render verification)
// ---------------------------------------------------------------------------

/// A sample conversation covering every bubble type (loaded with
/// Alt+Shift+S and asserted by the headless render test).
pub fn sample_conversation() -> Vec<ChatMsg> {
    vec![
        ChatMsg::system("New conversation — I can manage your installations."),
        ChatMsg::user("Create a new installation with the Sodium and Lithium mods"),
        ChatMsg::assistant(
            "Sure — I'll create a \"Sodium Hub\" installation on 1.21.11 and add both mods.",
        ),
        ChatMsg::action(
            "create_installation",
            "Created \"Sodium Hub\" (Minecraft 1.21.11)",
            true,
        ),
        ChatMsg::action("add_mod", "Added Sodium 0.5.11", true),
        ChatMsg::action(
            "add_mod",
            "Could not find \"lithium\" for 1.21.11 — check the mod name",
            false,
        ),
        ChatMsg::user("Actually, delete the old \"Legacy\" installation."),
        ChatMsg::confirm("permanently delete installation 'Legacy' (3 mods, 1 resource packs)"),
        ChatMsg::system("Cancelled — the action was not executed."),
        ChatMsg::error("LLM server not reachable at http://localhost:11434/v1"),
        ChatMsg::assistant("The installation is ready — press Play to start it."),
        ChatMsg::system("Sample conversation (loaded with Alt+Shift+S)."),
    ]
}

// ---------------------------------------------------------------------------
// Tests (offline; pure helpers — the headless render tests live in
// app.rs, where the AppState test constructor is)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn markdown_job_strips_markers_and_styles_spans() {
        let job = super::markdown_job("Made **Modded** with `sodium` and *x*", 13.0, 400.0);
        assert_eq!(job.text, "Made Modded with sodium and *x*");
        // plain, bold, plain, code, plain
        assert_eq!(job.sections.len(), 5);
        assert_eq!(job.sections[1].format.color, eframe::egui::Color32::WHITE);
        // Unclosed markers stay literal.
        let job = super::markdown_job("a **b", 13.0, 400.0);
        assert_eq!(job.text, "a **b");
    }

    #[test]
    fn humanize_action_names() {
        assert_eq!(
            super::humanize_action("create_installation"),
            "Create installation"
        );
        assert_eq!(super::humanize_action("play"), "Play");
        assert_eq!(super::humanize_action(""), "");
    }

    use super::*;

    #[test]
    fn sample_conversation_covers_every_bubble_type() {
        let msgs = sample_conversation();
        let roles: Vec<ChatRole> = msgs.iter().map(|m| m.role).collect();
        for role in [
            ChatRole::User,
            ChatRole::Assistant,
            ChatRole::Action,
            ChatRole::Confirm,
            ChatRole::System,
            ChatRole::Error,
        ] {
            assert!(roles.contains(&role), "sample covers {role:?}");
        }
        for msg in &msgs {
            if msg.role == ChatRole::Action {
                assert!(msg.action.is_some(), "action messages carry a summary");
            } else {
                assert!(msg.action.is_none(), "{:?} carries no summary", msg.role);
            }
        }
        assert!(msgs
            .iter()
            .any(|m| m.role == ChatRole::Action && m.action.as_ref().unwrap().ok));
        assert!(msgs
            .iter()
            .any(|m| m.role == ChatRole::Action && !m.action.as_ref().unwrap().ok));
    }

    #[test]
    fn thinking_dots_cycle_one_to_three() {
        assert_eq!(thinking_dots(0.0), 1);
        assert_eq!(thinking_dots(0.33), 1);
        assert_eq!(thinking_dots(0.34), 2);
        assert_eq!(thinking_dots(0.5), 2);
        assert_eq!(thinking_dots(0.67), 3);
        assert_eq!(thinking_dots(1.02), 1, "the cycle repeats");
        assert_eq!(thinking_dots(-5.0), 1, "negative time clamps");
    }
}
