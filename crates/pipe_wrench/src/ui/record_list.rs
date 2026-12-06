//! Virtualized Record list pane (`§5.1`, `NFR-1`, `NFR-6`, `D-14`, `D-26`, `D-29`).
//!
//! Uses `egui_extras::TableBuilder` with uniform row height and full-row hit-testing (`Sense::click_and_drag()`)
//! so 250,000+ records stay smooth with zero dead click zones.
//! Features:
//! - Top navigation toolbar (`|<` First, `<` Prev, clickable `Rec # / Total` inline numeric jump
//!   control, `>` Next, `>|` Last, plus `Prev Page` / `Page X of Y` / `Next Page` / `Load All` when paged)
//! - Full-row selection (`Click`, `Ctrl+Click`, `Shift+Click`), keyboard navigation (`Arrow`/`Page`/`Home`/`End`),
//!   drag-and-drop row reordering with accent drop-target line, `Ctrl+C` clipboard copy, and right-click context menu
//! - Dedicated bottom CRUD / Reorder footer bar (`+` green Insert Record, `↑` Move Up, `↓` Move Down, `-` red Delete).

use egui::{CornerRadius, Frame, Margin, RichText, Sense, Stroke, Ui};
use egui_extras::{Column, TableBuilder};

use crate::config::AppSettings;
use crate::state::{MessagesFlashTarget, SessionState};
use crate::ui::icons::{
    icon_button, icon_labeled_button, icon_menu_button, icon_menu_button_tinted, IconKind,
};
use crate::ui::theme::{
    apply_unified_control_metrics, message_type_pill_colors_with_delim, paint_left_accent_bar,
    render_pill_badge, ThemePalette, CONTROL_HEIGHT,
};

/// Actions triggered from the `Records` table context menu or keyboard shortcuts (`D-26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordListAction {
    /// No external action needed.
    None,
    /// Open the Save Selected Records file dialog (`FS-1`).
    SaveSelectedRecords,
    /// Paste HL7 message(s) from the system clipboard (`Edit -> Paste Message(s)`).
    PasteFromClipboard,
    /// Open the WinMerge-style side-by-side Compare window for two explicitly selected messages.
    CompareMessages(usize, usize),
    /// Open the WinMerge-style side-by-side Compare window from the current 1- or 2-message selection.
    CompareSelected,
}

/// Maximum number of messages that can be compared simultaneously (1 Baseline + up to 4 Targets).
pub use crate::state::MAX_COMPARE_MESSAGES;

/// Returns `true` when the bottom Messages toolbar Compare button should be enabled
/// (`1..=MAX_COMPARE_MESSAGES` selected).
pub fn can_compare_selected_records(selected_count: usize) -> bool {
    (1..=MAX_COMPARE_MESSAGES).contains(&selected_count)
}

/// Render the virtualized record list pane, top navigation bar, full-row hit-testing,
/// drag-and-drop row reordering, and bottom CRUD / Reorder footer bar (`NFR-6`, `D-26`, `D-29`).
pub fn show_record_list(
    ui: &mut Ui,
    state: &mut SessionState,
    settings: &AppSettings,
) -> RecordListAction {
    let palette = ThemePalette::for_visuals(ui.visuals());
    let total_all = state.summaries.len();
    let visible_count = state.visible_record_count();
    let (cur_pos_1_based, _, _) = state.record_position_counts();

    const FLASH_DURATION_SECS: f32 = 0.5;
    const BADGE_DURATION_SECS: f32 = 2.0;

    let mut flash_strength = 0.0_f32;
    let mut flash_target: Option<MessagesFlashTarget> = None;
    let mut badge_info: Option<(&'static str, f32)> = None;

    state
        .row_flash_timestamps
        .retain(|_, ts| ts.elapsed().as_secs_f32() < FLASH_DURATION_SECS);

    if let Some(cue) = state.messages_change_cue.as_ref() {
        let elapsed = cue.triggered_at.elapsed().as_secs_f32();
        if elapsed >= BADGE_DURATION_SECS {
            state.messages_change_cue = None;
        } else {
            ui.ctx().request_repaint();
            let flash_t = (1.0 - elapsed / FLASH_DURATION_SECS).clamp(0.0, 1.0);
            flash_strength = flash_t * flash_t;
            flash_target = Some(cue.target.clone());
            let badge_alpha = if elapsed < 1.4 {
                1.0
            } else {
                (1.0 - (elapsed - 1.4) / 0.6).clamp(0.0, 1.0)
            };
            badge_info = Some((cue.kind.badge_label(), badge_alpha));
        }
    }
    if !state.row_flash_timestamps.is_empty() {
        ui.ctx().request_repaint();
    }

    // Header row: Heading + Filter status / Clear + Transient change cue badge
    ui.horizontal(|ui| {
        ui.heading("Messages");
        if state.filtered_record_indices.is_some() {
            ui.colored_label(
                palette.accent,
                format!("Showing {visible_count} of {total_all}"),
            );
            if icon_labeled_button(ui, IconKind::Close, "Clear", true, None)
                .on_hover_text("Clear Message List Filter (Esc)")
                .clicked()
            {
                state.clear_filter(settings);
            }
        } else {
            ui.weak(format!(
                "({total_all} total, {} selected)",
                state.selected_records.len()
            ));
        }
        if let Some((badge_label, alpha)) = badge_info {
            if alpha > 0.0 {
                Frame::NONE
                    .fill(palette.accent.gamma_multiply(0.14 * alpha))
                    .stroke(Stroke::new(
                        1.0_f32,
                        palette.accent.gamma_multiply(0.55 * alpha),
                    ))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(badge_label)
                                    .small()
                                    .strong()
                                    .color(palette.accent.gamma_multiply(alpha)),
                            )
                            .selectable(false),
                        );
                    });
            }
        }
    });

    // Top Navigation Bar: strictly dedicated to navigation & paging (`First`, `Prev`, `Msg # / Total`, `Next`, `Last`)
    ui.horizontal(|ui| {
        apply_unified_control_metrics(ui);
        ui.spacing_mut().item_spacing.x = 4.0;
        let can_prev = visible_count > 0 && cur_pos_1_based > 1;
        let can_next = visible_count > 0 && cur_pos_1_based < visible_count;

        if icon_button(
            ui,
            IconKind::First,
            can_prev,
            None,
            egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
            "First Message (Home)",
        )
        .clicked()
        {
            let _ = state.navigate_first_record(settings);
        }
        if icon_button(
            ui,
            IconKind::Prev,
            can_prev,
            None,
            egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
            "Previous Message (Up Arrow)",
        )
        .clicked()
        {
            let _ = state.navigate_prev_record(settings);
        }

        if state.record_jump_active {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut state.record_jump_input)
                    .id_salt("record_jump_inline_input")
                    .font(egui::TextStyle::Monospace)
                    .desired_width(72.0),
            );
            if state.focus_record_jump_input {
                resp.request_focus();
                state.focus_record_jump_input = false;
            }
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
            if enter {
                let _ = state.commit_record_jump_input(settings);
            } else if esc || (resp.lost_focus() && !enter) {
                state.record_jump_active = false;
            }
        } else {
            let pos_label = state.format_record_position_label();
            if ui
                .add_enabled(
                    visible_count > 0,
                    egui::Button::new(RichText::new(pos_label).monospace().strong()),
                )
                .on_hover_text("Jump to Message (Ctrl+G)")
                .clicked()
            {
                state.begin_record_jump();
            }
        }

        if icon_button(
            ui,
            IconKind::Next,
            can_next,
            None,
            egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
            "Next Message (Down Arrow)",
        )
        .clicked()
        {
            let _ = state.navigate_next_record(settings);
        }
        if icon_button(
            ui,
            IconKind::Last,
            can_next,
            None,
            egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
            "Last Message (End)",
        )
        .clicked()
        {
            let _ = state.navigate_last_record(settings);
        }
    });

    // Bounded Windowing / Paging Controls when visible messages exceed `settings.max_records_per_page` (§5.1, NFR-1)
    let is_paged = state.is_record_list_paged(settings);
    if is_paged {
        let total_pages = state.total_record_pages(settings);
        let cur_page_1_based = (state.record_page_index + 1).min(total_pages);
        let can_prev_page = state.record_page_index > 0;
        let can_next_page = state.record_page_index + 1 < total_pages;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui
                .add_enabled(can_prev_page, egui::Button::new("Prev Page").small())
                .on_hover_text("Previous Message Page")
                .clicked()
            {
                let _ = state.navigate_prev_record_page(settings);
            }
            ui.colored_label(
                palette.accent,
                RichText::new(format!("Page {cur_page_1_based} of {total_pages}"))
                    .monospace()
                    .strong(),
            );
            if ui
                .add_enabled(can_next_page, egui::Button::new("Next Page").small())
                .on_hover_text("Next Message Page")
                .clicked()
            {
                let _ = state.navigate_next_record_page(settings);
            }
            if ui
                .small_button("Load All")
                .on_hover_text("Show all visible messages in a single unpaged view")
                .clicked()
            {
                state.load_all_record_pages();
            }
        });
    }
    ui.separator();

    let mut clicked_row: Option<(usize, bool, bool)> = None;
    let mut copy_requested = false;
    let mut cut_requested = false;
    let mut duplicate_requested = false;
    let mut select_all_requested = false;
    let mut escape_selection_requested = false;
    let mut insert_requested = false;
    let mut move_up_requested = false;
    let mut move_down_requested = false;
    let mut delete_requested = false;
    let mut drag_drop_pair: Option<(usize, usize)> = None;
    let mut action = RecordListAction::None;

    let modal_blocking = state.modal_alert.is_some()
        || state.delete_confirm_dialog.is_some()
        || state.about_open
        || state.preferences_open
        || state.shortcuts_help_open;
    let can_handle_shortcuts =
        !ui.ctx().wants_keyboard_input() && !state.record_jump_active && !modal_blocking;

    if can_handle_shortcuts {
        let cur_vis_pos = if visible_count > 0 {
            cur_pos_1_based.saturating_sub(1).min(visible_count - 1)
        } else {
            0
        };
        let mut next_vis_pos: Option<(usize, bool)> = None;
        let mut paste_key_without_event = false;

        ui.input(|i| {
            let cmd = i.modifiers.command || i.modifiers.ctrl;
            let shift = i.modifiers.shift;
            let alt = i.modifiers.alt;

            if cmd && !shift && !alt && i.key_pressed(egui::Key::V) {
                let has_paste_ev = i
                    .events
                    .iter()
                    .any(|ev| matches!(ev, egui::Event::Paste(_)));
                if !has_paste_ev {
                    paste_key_without_event = true;
                }
            }

            if visible_count > 0 {
                if cmd && !shift && !alt && i.key_pressed(egui::Key::A) {
                    select_all_requested = true;
                } else if i.key_pressed(egui::Key::Escape) && !state.search_bar_open {
                    escape_selection_requested = true;
                } else if alt && !cmd && i.key_pressed(egui::Key::ArrowUp) {
                    move_up_requested = true;
                } else if alt && !cmd && i.key_pressed(egui::Key::ArrowDown) {
                    move_down_requested = true;
                } else if !alt && !cmd {
                    if i.key_pressed(egui::Key::ArrowDown) {
                        next_vis_pos = Some(((cur_vis_pos + 1).min(visible_count - 1), shift));
                    } else if i.key_pressed(egui::Key::ArrowUp) {
                        next_vis_pos = Some((cur_vis_pos.saturating_sub(1), shift));
                    } else if i.key_pressed(egui::Key::PageDown) {
                        next_vis_pos = Some(((cur_vis_pos + 25).min(visible_count - 1), shift));
                    } else if i.key_pressed(egui::Key::PageUp) {
                        next_vis_pos = Some((cur_vis_pos.saturating_sub(25), shift));
                    } else if i.key_pressed(egui::Key::Home) {
                        next_vis_pos = Some((0, shift));
                    } else if i.key_pressed(egui::Key::End) {
                        next_vis_pos = Some((visible_count - 1, shift));
                    } else if i.key_pressed(egui::Key::Delete)
                        || i.key_pressed(egui::Key::Backspace)
                    {
                        delete_requested = true;
                    }
                }

                if i.events.iter().any(|ev| matches!(ev, egui::Event::Copy))
                    || (cmd && !shift && !alt && i.key_pressed(egui::Key::C))
                {
                    copy_requested = true;
                }
                if i.events.iter().any(|ev| matches!(ev, egui::Event::Cut))
                    || (cmd && !shift && !alt && i.key_pressed(egui::Key::X))
                {
                    cut_requested = true;
                }
                if cmd && !shift && !alt && i.key_pressed(egui::Key::D) {
                    duplicate_requested = true;
                }
            }
        });

        if paste_key_without_event {
            action = RecordListAction::PasteFromClipboard;
        }
        if select_all_requested {
            state.select_all_visible_records(settings);
        } else if escape_selection_requested {
            state.clear_or_collapse_selection();
        } else if let Some((pos, shift_range)) = next_vis_pos {
            let maybe_doc_idx = match state.filtered_record_indices.as_ref() {
                Some(v) => v.get(pos).copied(),
                None => (pos < state.doc.len()).then_some(pos),
            };
            if let Some(new_doc_idx) = maybe_doc_idx {
                if shift_range || Some(new_doc_idx) != state.selected_record {
                    state.select_record_with_modifiers(new_doc_idx, false, shift_range, settings);
                    state.scroll_to_record = true;
                }
            }
        }
    }

    let follow_tail_scroll = state.scroll_to_tail;
    state.scroll_to_tail = false;
    if follow_tail_scroll && is_paged {
        state.record_page_index = state.total_record_pages(settings).saturating_sub(1);
    }

    let (page_indices, _page_start_offset) = state.current_page_visible_indices(settings);
    let page_len = page_indices.len();
    let can_reorder = state.filtered_record_indices.is_none() && state.doc.len() > 1;
    let can_move_up = state.can_move_selected_records_up();
    let can_move_down = state.can_move_selected_records_down();
    let has_selection = !state.selected_records.is_empty();

    // Dock the bottom CRUD & Reorder Action Bar flush to the bottom of the Messages pane
    // BEFORE rendering the TableBuilder inside an isolated CentralPanel so vertical column
    // divider lines terminate cleanly above the toolbar and never bleed through it (D-29).
    let bottom_bar_resp = egui::TopBottomPanel::bottom("messages_bottom_toolbar")
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::NONE
                .fill(palette.side_panel_bg)
                .inner_margin(Margin::symmetric(8, 4)),
        )
        .show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                apply_unified_control_metrics(ui);
                ui.spacing_mut().item_spacing.x = 8.0;

                if icon_button(
                    ui,
                    IconKind::Add,
                    true,
                    Some(palette.accent_green),
                    egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
                    "Insert New Message below selection",
                )
                .clicked()
                {
                    insert_requested = true;
                }

                if icon_button(
                    ui,
                    IconKind::Copy,
                    has_selection,
                    None,
                    egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
                    "Copy Selected Message(s) (Ctrl+C)",
                )
                .clicked()
                {
                    copy_requested = true;
                }

                if icon_button(
                    ui,
                    IconKind::Paste,
                    true,
                    None,
                    egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
                    "Paste HL7 message(s) from clipboard (Ctrl+V)",
                )
                .clicked()
                {
                    action = RecordListAction::PasteFromClipboard;
                }

                if icon_button(
                    ui,
                    IconKind::MoveUp,
                    can_move_up,
                    None,
                    egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
                    "Move Selected Message(s) Up",
                )
                .clicked()
                {
                    move_up_requested = true;
                }

                if icon_button(
                    ui,
                    IconKind::MoveDown,
                    can_move_down,
                    None,
                    egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
                    "Move Selected Message(s) Down",
                )
                .clicked()
                {
                    move_down_requested = true;
                }

                ui.separator();

                if icon_button(
                    ui,
                    IconKind::Delete,
                    has_selection,
                    Some(palette.accent_red),
                    egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT),
                    "Delete Selected Message(s)",
                )
                .clicked()
                {
                    delete_requested = true;
                }
            });
        });

    // Crisp 1px top border separating the table from the docked bottom toolbar
    let bar_rect = bottom_bar_resp.response.rect;
    ui.painter().line_segment(
        [
            egui::pos2(bar_rect.left(), bar_rect.top()),
            egui::pos2(bar_rect.right(), bar_rect.top()),
        ],
        Stroke::new(1.0_f32, palette.divider),
    );

    let scroll_target_vis_row = if state.scroll_to_record {
        state
            .selected_record
            .and_then(|sel| page_indices.iter().position(|&i| i == sel))
    } else {
        None
    };
    state.scroll_to_record = false;

    let mut dragged_from = state.dragged_record_index;
    let pointer_released = ui.input(|i| i.pointer.any_released());
    let pointer_pos = ui.input(|i| i.pointer.hover_pos());

    let mut clear_filter_requested = false;
    egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show_inside(ui, |ui| {
            let clip_rect = ui.available_rect_before_wrap();
            ui.set_clip_rect(clip_rect);

            if page_len == 0 {
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
                    if state.filtered_record_indices.is_some() {
                        ui.label(
                            RichText::new("No messages match the active filter.")
                                .color(palette.muted_text),
                        );
                        ui.add_space(8.0);
                        if icon_labeled_button(
                            ui,
                            IconKind::Close,
                            "Clear Filter",
                            true,
                            Some(palette.accent),
                        )
                        .on_hover_text("Clear active filter (Esc)")
                        .clicked()
                        {
                            clear_filter_requested = true;
                        }
                    } else {
                        ui.label(RichText::new("No messages loaded.").color(palette.muted_text));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if icon_labeled_button(
                                ui,
                                IconKind::Add,
                                "New Message",
                                true,
                                Some(palette.accent_green),
                            )
                            .on_hover_text("Insert a new HL7 message")
                            .clicked()
                            {
                                insert_requested = true;
                            }
                            if icon_labeled_button(ui, IconKind::Paste, "Paste", true, None)
                                .on_hover_text("Paste HL7 message(s) from clipboard (Ctrl+V)")
                                .clicked()
                            {
                                action = RecordListAction::PasteFromClipboard;
                            }
                        });
                    }
                });
                return;
            }

            let table_max_height = ui.available_height().max(40.0);
            ui.spacing_mut().item_spacing.x = 4.0;

            let (idx_col_w, type_col_w, ctrl_col_w) =
                compute_record_table_column_widths(ui, state, &page_indices);

            const ROW_HEIGHT: f32 = 24.0;
            if follow_tail_scroll && page_len > 0 {
                ui.ctx().request_repaint();
            }

            let mut table = TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .sense(Sense::click_and_drag())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::initial(idx_col_w).at_least(24.0).clip(true)) // #
                .column(Column::initial(type_col_w).at_least(56.0).clip(true)) // Type (MSH-9 pill badge)
                .column(Column::initial(ctrl_col_w).at_least(64.0).clip(true)) // Control ID (MSH-10)
                .column(Column::remainder().at_least(48.0).clip(true)) // Timestamp (MSH-7)
                .min_scrolled_height(0.0)
                .max_scroll_height(table_max_height);

            if follow_tail_scroll && page_len > 0 {
                table = table.scroll_to_row(page_len - 1, Some(egui::Align::BOTTOM));
            } else if let Some(vis_row) = scroll_target_vis_row {
                table = table.scroll_to_row(vis_row, Some(egui::Align::Center));
            }

            let scroll_out = table
                .header(ROW_HEIGHT, |mut header| {
                    header.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(RichText::new("#").strong())
                                    .wrap_mode(egui::TextWrapMode::Truncate)
                                    .selectable(false),
                            );
                        });
                    });
                    header.col(|ui| {
                        ui.add(
                            egui::Label::new(RichText::new("Type").strong())
                                .wrap_mode(egui::TextWrapMode::Truncate)
                                .selectable(false),
                        );
                    });
                    header.col(|ui| {
                        ui.add(
                            egui::Label::new(RichText::new("Control ID").strong())
                                .wrap_mode(egui::TextWrapMode::Truncate)
                                .selectable(false),
                        );
                    });
                    header.col(|ui| {
                        ui.add(
                            egui::Label::new(RichText::new("Timestamp").strong())
                                .wrap_mode(egui::TextWrapMode::Truncate)
                                .selectable(false),
                        );
                    });
                })
                .body(|body| {
                    body.rows(24.0, page_len, |mut row| {
                        let page_row_idx = row.index();
                        let Some(&doc_idx) = page_indices.get(page_row_idx) else {
                            return;
                        };
                        let Some(summary) = state.summaries.get(doc_idx) else {
                            return;
                        };
                        let is_selected = state.selected_records.contains(&doc_idx);
                        let is_primary = state.selected_record == Some(doc_idx);

                        row.set_selected(is_selected);

                        // Column 1: # (right-aligned numeric index with 3px left accent bar when active)
                        row.col(|ui| {
                            if is_primary {
                                paint_left_accent_bar(ui, ui.max_rect(), palette.accent);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("{}", doc_idx + 1))
                                                .monospace()
                                                .color(if is_primary {
                                                    palette.primary_text
                                                } else {
                                                    palette.muted_text
                                                }),
                                        )
                                        .selectable(false),
                                    );
                                },
                            );
                        });

                        // Column 2: Message Type Pill Badge
                        row.col(|ui| {
                            let badge_label = if summary.message_type.is_empty() {
                                "MSH"
                            } else {
                                summary.message_type.as_str()
                            };
                            let component_sep = state
                                .doc
                                .records
                                .get(doc_idx)
                                .map_or('^', |r| char::from(r.delimiters().component));
                            let pill_colors = message_type_pill_colors_with_delim(
                                badge_label,
                                component_sep,
                                palette.is_dark,
                            );
                            render_pill_badge(ui, badge_label, pill_colors);
                        });

                        // Column 3: Control ID
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&summary.control_id)
                                        .monospace()
                                        .color(palette.primary_text),
                                )
                                .wrap_mode(egui::TextWrapMode::Truncate)
                                .selectable(false),
                            );
                        });

                        // Column 4: Timestamp
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&summary.timestamp)
                                        .monospace()
                                        .color(palette.muted_text),
                                )
                                .wrap_mode(egui::TextWrapMode::Truncate)
                                .selectable(false),
                            );
                        });

                        // Full-row click, right-click context menu, and drag-and-drop hit-testing (zero dead zones, D-29).
                        let row_resp = row.response();
                        let row_flash_alpha =
                            if let Some(ts) = state.row_flash_timestamps.get(&doc_idx) {
                                let t = (1.0 - ts.elapsed().as_secs_f32() / FLASH_DURATION_SECS)
                                    .clamp(0.0, 1.0);
                                t * t
                            } else if flash_strength > 0.0 {
                                let matches_target = match flash_target.as_ref() {
                                    Some(MessagesFlashTarget::AllVisibleRows) => true,
                                    Some(MessagesFlashTarget::RowRange(range)) => {
                                        range.contains(&doc_idx)
                                    }
                                    Some(MessagesFlashTarget::RowIndices(indices)) => {
                                        indices.contains(&doc_idx)
                                    }
                                    Some(MessagesFlashTarget::ContainerAndActiveRow) => is_primary,
                                    None => false,
                                };
                                if matches_target {
                                    flash_strength
                                } else {
                                    0.0
                                }
                            } else {
                                0.0
                            };
                        if row_flash_alpha > 0.0 {
                            row_resp.ctx.layer_painter(row_resp.layer_id).rect_filled(
                                row_resp.rect,
                                CornerRadius::ZERO,
                                palette.accent.gamma_multiply(0.16 * row_flash_alpha),
                            );
                        }
                        if row_resp.clicked() {
                            let (ctrl, shift) = row_resp.ctx.input(|i| {
                                (i.modifiers.command || i.modifiers.ctrl, i.modifiers.shift)
                            });
                            clicked_row = Some((doc_idx, ctrl, shift));
                        }
                        if row_resp.secondary_clicked() && !is_selected {
                            clicked_row = Some((doc_idx, false, false));
                        }

                        // Drag-and-drop row reordering (single or multi-selection block) with drop-target line
                        if can_reorder {
                            if row_resp.drag_started() {
                                dragged_from = Some(doc_idx);
                            }
                            if let Some(src_idx) = dragged_from {
                                let dragging_multi = state.selected_records.contains(&src_idx)
                                    && state.selected_records.len() > 1;
                                let is_part_of_drag = if dragging_multi {
                                    state.selected_records.contains(&doc_idx)
                                } else {
                                    doc_idx == src_idx
                                };
                                if let Some(pos) = pointer_pos {
                                    if row_resp.rect.contains(pos) && !is_part_of_drag {
                                        let y = if src_idx > doc_idx {
                                            row_resp.rect.top()
                                        } else {
                                            row_resp.rect.bottom()
                                        };
                                        row_resp.ctx.layer_painter(row_resp.layer_id).line_segment(
                                            [
                                                egui::pos2(row_resp.rect.left(), y),
                                                egui::pos2(row_resp.rect.right(), y),
                                            ],
                                            Stroke::new(2.0_f32, palette.accent),
                                        );
                                        if pointer_released {
                                            drag_drop_pair = Some((src_idx, doc_idx));
                                        }
                                    }
                                }
                            }
                        }

                        row_resp.context_menu(|ui| {
                            let sel_count = state.selected_records.len();
                            if can_compare_selected_records(sel_count) {
                                let label = if sel_count == 1 {
                                    "Compare Against Clipboard / Baseline...".to_string()
                                } else if sel_count == 2 {
                                    let pair: Vec<usize> =
                                        state.selected_records.iter().copied().collect();
                                    format!(
                                        "Compare Selected Messages (#{} vs #{})",
                                        pair[0] + 1,
                                        pair[1] + 1
                                    )
                                } else {
                                    format!("Compare {sel_count} Messages (First as Baseline)")
                                };
                                if icon_menu_button(ui, IconKind::Compare, &label, None, true)
                                    .clicked()
                                {
                                    action = RecordListAction::CompareSelected;
                                    ui.close_menu();
                                }
                                ui.separator();
                            }
                            if icon_menu_button_tinted(
                                ui,
                                IconKind::Add,
                                "Insert New Message",
                                None,
                                true,
                                Some(palette.accent_green),
                            )
                            .clicked()
                            {
                                insert_requested = true;
                                ui.close_menu();
                            }
                            ui.separator();
                            if icon_menu_button(
                                ui,
                                IconKind::MoveUp,
                                "Move Message Up",
                                None,
                                can_move_up,
                            )
                            .clicked()
                            {
                                move_up_requested = true;
                                ui.close_menu();
                            }
                            if icon_menu_button(
                                ui,
                                IconKind::MoveDown,
                                "Move Message Down",
                                None,
                                can_move_down,
                            )
                            .clicked()
                            {
                                move_down_requested = true;
                                ui.close_menu();
                            }
                            ui.separator();
                            if icon_menu_button(
                                ui,
                                IconKind::Copy,
                                "Copy Selected Message(s)",
                                Some("Ctrl+C"),
                                true,
                            )
                            .clicked()
                            {
                                copy_requested = true;
                                ui.close_menu();
                            }
                            if icon_menu_button(
                                ui,
                                IconKind::Save,
                                "Save Selected Messages...",
                                None,
                                true,
                            )
                            .clicked()
                            {
                                action = RecordListAction::SaveSelectedRecords;
                                ui.close_menu();
                            }
                            ui.separator();
                            if icon_menu_button_tinted(
                                ui,
                                IconKind::Delete,
                                "Delete Message(s)",
                                None,
                                true,
                                Some(palette.accent_red),
                            )
                            .clicked()
                            {
                                delete_requested = true;
                                ui.close_menu();
                            }
                        });
                    });
                });

            if !follow_tail_scroll {
                let max_offset_y =
                    (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0);
                let distance_from_bottom = (max_offset_y - scroll_out.state.offset.y).max(0.0);
                state.follow_tail_active = distance_from_bottom <= ROW_HEIGHT * 2.0;
            } else {
                state.follow_tail_active = true;
            }

            if flash_strength > 0.0
                && matches!(
                    flash_target.as_ref(),
                    Some(MessagesFlashTarget::ContainerAndActiveRow)
                )
            {
                ui.painter().rect_stroke(
                    clip_rect.shrink(1.0),
                    CornerRadius::same(2),
                    Stroke::new(
                        2.0_f32,
                        palette.accent.gamma_multiply(0.65 * flash_strength),
                    ),
                    egui::StrokeKind::Inside,
                );
            }
        });

    if pointer_released {
        state.dragged_record_index = None;
    } else {
        state.dragged_record_index = dragged_from;
        if let (Some(src_idx), Some(pos)) = (dragged_from, pointer_pos) {
            let drag_count =
                if state.selected_records.contains(&src_idx) && state.selected_records.len() > 1 {
                    state.selected_records.len()
                } else {
                    1
                };
            let label = if drag_count > 1 {
                format!("Moving {drag_count} messages")
            } else {
                format!("Moving Message #{}", src_idx + 1)
            };
            let layer_id = egui::LayerId::new(
                egui::Order::Tooltip,
                egui::Id::new("record_list_drag_ghost"),
            );
            let painter = ui.ctx().layer_painter(layer_id);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let galley = painter.layout_no_wrap(label, font, palette.primary_text);
            let pad = egui::vec2(8.0, 4.0);
            let ghost_rect =
                egui::Rect::from_min_size(pos + egui::vec2(14.0, 10.0), galley.size() + pad * 2.0);
            painter.rect_filled(ghost_rect, CornerRadius::same(6), palette.elevated_bg);
            painter.rect_stroke(
                ghost_rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, palette.accent),
                egui::StrokeKind::Middle,
            );
            painter.galley(ghost_rect.min + pad, galley, palette.primary_text);
        }
    }

    if clear_filter_requested {
        state.clear_filter(settings);
    }

    if let Some((idx, ctrl_toggle, shift_range)) = clicked_row {
        if let Some(focused_id) = ui.ctx().memory(|m| m.focused()) {
            ui.ctx().memory_mut(|m| m.surrender_focus(focused_id));
        }
        state.select_record_with_modifiers(idx, ctrl_toggle, shift_range, settings);
    }

    if let Some((from_idx, to_idx)) = drag_drop_pair {
        let _ = state.reorder_record_drag(from_idx, to_idx, settings);
    } else if insert_requested {
        let _ = state.insert_new_scaffold_record(settings);
    } else if duplicate_requested {
        let _ = state.duplicate_selected_records(settings);
    } else if move_up_requested {
        let _ = state.move_selected_records_up(settings);
    } else if move_down_requested {
        let _ = state.move_selected_records_down(settings);
    }

    if (copy_requested || cut_requested) && !state.selected_records.is_empty() {
        let clip_text = state.format_selected_records_for_clipboard(settings);
        ui.ctx().copy_text(clip_text);
        if cut_requested {
            delete_requested = true;
        } else {
            state.status_message = format!(
                "Copied {} message(s) to clipboard.",
                state.selected_records.len()
            );
        }
    }

    if delete_requested && !state.selected_records.is_empty() {
        let indices: Vec<usize> = state.selected_records.iter().copied().collect();
        let _ = state.request_delete_records(indices, settings);
    }

    action
}

/// Horizontal cell padding on the 4px grid (`8.0 px`) added to measured content widths.
const TABLE_CELL_HORIZONTAL_PADDING: f32 = 8.0;
/// Pill badge horizontal chrome (`8.0` left + `8.0` right inner margin + `2.0` border stroke).
const PILL_BADGE_CHROME_WIDTH: f32 = 18.0;
/// Maximum rows sampled when auto-sizing initial column widths so 250k+ files stay O(1).
const COLUMN_AUTOSIZE_SAMPLE_LIMIT: usize = 256;

fn snap_up_to_4px(width: f32) -> f32 {
    (width / 4.0).ceil() * 4.0
}

/// Compute snug content-fitted initial widths (snapped to the 4px grid with `8.0` horizontal
/// padding) for the `#`, `Type`, and `Control ID` columns so `Timestamp` receives the remaining
/// pane width without dead space between columns.
pub(crate) fn compute_record_table_column_widths(
    ui: &Ui,
    state: &SessionState,
    page_indices: &[usize],
) -> (f32, f32, f32) {
    let body_font = egui::TextStyle::Body.resolve(ui.style());
    let mono_font = egui::TextStyle::Monospace.resolve(ui.style());
    let small_mono_font = egui::FontId::monospace(egui::TextStyle::Small.resolve(ui.style()).size);

    let max_doc_idx = page_indices.iter().copied().max().unwrap_or(0);
    let max_idx_str = format!("{}", max_doc_idx + 1);

    let mut max_idx_w = 0.0_f32;
    let mut max_type_w = 0.0_f32;
    let mut max_ctrl_w = 0.0_f32;

    ui.fonts(|fonts| {
        let measure = |text: &str, font: &egui::FontId| -> f32 {
            fonts
                .layout_no_wrap(text.to_string(), font.clone(), egui::Color32::WHITE)
                .size()
                .x
        };

        max_idx_w = measure("#", &body_font).max(measure(&max_idx_str, &mono_font));
        max_type_w = measure("Type", &body_font);
        max_ctrl_w = measure("Control ID", &body_font);

        for &doc_idx in page_indices.iter().take(COLUMN_AUTOSIZE_SAMPLE_LIMIT) {
            if let Some(summary) = state.summaries.get(doc_idx) {
                let badge_label = if summary.message_type.is_empty() {
                    "MSH"
                } else {
                    summary.message_type.as_str()
                };
                let pill_w = measure(badge_label, &small_mono_font) + PILL_BADGE_CHROME_WIDTH;
                max_type_w = max_type_w.max(pill_w);

                if !summary.control_id.is_empty() {
                    max_ctrl_w = max_ctrl_w.max(measure(&summary.control_id, &mono_font));
                }
            }
        }
    });

    let idx_w = snap_up_to_4px(max_idx_w + TABLE_CELL_HORIZONTAL_PADDING).clamp(24.0, 72.0);
    let type_w = snap_up_to_4px(max_type_w + TABLE_CELL_HORIZONTAL_PADDING).clamp(56.0, 140.0);
    let ctrl_w = snap_up_to_4px(max_ctrl_w + TABLE_CELL_HORIZONTAL_PADDING).clamp(64.0, 160.0);
    (idx_w, type_w, ctrl_w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppSettings;
    use crate::ui::theme::apply_design_system;

    #[test]
    fn record_table_column_widths_are_snug_4px_aligned_and_leave_room_for_timestamp() {
        let mut state = SessionState::new();
        let settings = AppSettings::default();
        let raw = concat!(
            "MSH|^~\\&|EHR|HOSP|LAB|LAB|20261123101500||ADT^A01|SYNTH0001|P|2.5.1\r",
            "MSH|^~\\&|LAB|LAB|EHR|HOSP|20261123101842||ORU^R01|SYNTH0002|P|2.5.1\r",
        );
        state.paste_from_text(raw, false, &settings);

        let ctx = egui::Context::default();
        let mut widths = (0.0_f32, 0.0_f32, 0.0_f32);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_design_system(ctx, Some(true));
            egui::CentralPanel::default().show(ctx, |ui| {
                widths = compute_record_table_column_widths(ui, &state, &[0, 1]);
            });
        });

        let (idx_w, type_w, ctrl_w) = widths;
        assert_eq!(idx_w % 4.0, 0.0);
        assert_eq!(type_w % 4.0, 0.0);
        assert_eq!(ctrl_w % 4.0, 0.0);
        assert!(idx_w <= 32.0, "expected snug # column, got {idx_w}");
        assert!(type_w <= 88.0, "expected snug Type column, got {type_w}");
        assert!(
            ctrl_w <= 96.0,
            "expected snug Control ID column, got {ctrl_w}"
        );
        // Combined width of first 3 columns + inter-column spacing leaves ample space for Timestamp in 350px pane
        assert!(
            idx_w + type_w + ctrl_w + 12.0 < 230.0,
            "expected remaining width for Timestamp in 350px pane, first 3 cols = {widths:?}"
        );
    }

    #[test]
    fn messages_change_cue_triggers_for_mutations_and_not_on_empty_launch() {
        use crate::state::MessagesChangeKind;
        use hl7_core::SortDirection;

        let mut state = SessionState::new();
        let settings = AppSettings {
            prompt_before_deleting: false,
            ..Default::default()
        };
        assert!(
            state.messages_change_cue.is_none(),
            "empty app launch must not trigger change cue"
        );

        let raw = concat!(
            "MSH|^~\\&|EHR|HOSP|LAB|LAB|20261123101500||ADT^A01|SYNTH0001|P|2.5.1\rPID|1||P1||DOE^JANE\r",
            "MSH|^~\\&|LAB|LAB|EHR|HOSP|20261123101000||ORU^R01|SYNTH0002|P|2.5.1\rPID|1||P2||SMITH^JOHN\r",
        );
        let count = state
            .paste_records_undoable(raw, &settings)
            .expect("paste succeeds");
        assert_eq!(count, 2);
        let cue = state.messages_change_cue.as_ref().expect("pasted cue");
        assert_eq!(cue.kind, MessagesChangeKind::Pasted);
        assert_eq!(cue.target, MessagesFlashTarget::RowRange(0..2));

        state
            .sort_records_by_msh7(SortDirection::Ascending, &settings)
            .expect("sort succeeds");
        let cue = state.messages_change_cue.as_ref().expect("sorted cue");
        assert_eq!(cue.kind, MessagesChangeKind::Sorted);
        assert_eq!(cue.target, MessagesFlashTarget::AllVisibleRows);

        let (modified, _) = state
            .scrub_loaded_records_undoable(Some("seed1"), &settings)
            .expect("scrub succeeds");
        assert!(modified > 0);
        let cue = state.messages_change_cue.as_ref().expect("scrubbed cue");
        assert_eq!(cue.kind, MessagesChangeKind::Scrubbed);
        assert_eq!(cue.target, MessagesFlashTarget::AllVisibleRows);

        state
            .request_delete_records(vec![0], &settings)
            .expect("delete succeeds");
        let cue = state.messages_change_cue.as_ref().expect("deleted cue");
        assert_eq!(cue.kind, MessagesChangeKind::Deleted);
        assert_eq!(cue.target, MessagesFlashTarget::ContainerAndActiveRow);
    }

    #[test]
    fn tcp_rx_tx_cues_and_follow_tail_state_work_cleanly() {
        use crate::state::MessagesChangeKind;
        use hl7_core::{Delimiters, Record, RecordFlags, RecordKind, SourceTerminator};

        let mut state = SessionState::new();
        let settings = AppSettings::default();
        assert!(state.follow_tail_active);

        let rec = Record::from_normalized_bytes(
            b"MSH|^~\\&|A|B|C|D|20261123101500||ADT^A01|TCP001|P|2.5.1".to_vec(),
            RecordKind::Msh,
            Delimiters::STANDARD,
            SourceTerminator::Cr,
            RecordFlags::default(),
        );
        state.append_records(vec![rec], crate::state::DataSource::TcpIp, &settings);
        state.trigger_messages_change_cue(
            MessagesChangeKind::TcpRx,
            MessagesFlashTarget::RowRange(0..1),
        );
        assert!(state.row_flash_timestamps.contains_key(&0));
        assert_eq!(
            state
                .messages_change_cue
                .as_ref()
                .map(|c| c.kind.badge_label()),
            Some("TCP Rx")
        );

        state.trigger_messages_change_cue(
            MessagesChangeKind::TcpTx,
            MessagesFlashTarget::RowIndices(vec![0]),
        );
        assert!(state.row_flash_timestamps.contains_key(&0));
        assert_eq!(
            state
                .messages_change_cue
                .as_ref()
                .map(|c| c.kind.badge_label()),
            Some("TCP Tx")
        );

        // When user scrolls up, follow_tail_active becomes false and incoming TCP does not set scroll_to_tail
        state.follow_tail_active = false;
        state.scroll_to_tail = false;
        let rec2 = Record::from_normalized_bytes(
            b"MSH|^~\\&|A|B|C|D|20261123101600||ADT^A01|TCP002|P|2.5.1".to_vec(),
            RecordKind::Msh,
            Delimiters::STANDARD,
            SourceTerminator::Cr,
            RecordFlags::default(),
        );
        state.append_records(vec![rec2], crate::state::DataSource::TcpIp, &settings);
        if state.follow_tail_active {
            state.scroll_to_tail = true;
        }
        assert!(!state.scroll_to_tail);
    }

    #[test]
    fn messages_pane_keyboard_shortcuts_work_and_respect_text_input_focus() {
        let mut state = SessionState::new();
        let settings = AppSettings {
            prompt_before_deleting: false,
            ..Default::default()
        };

        let raw = concat!(
            "MSH|^~\\&|EHR|HOSP|LAB|LAB|20261123101500||ADT^A01|K001|P|2.5.1\r",
            "MSH|^~\\&|EHR|HOSP|LAB|LAB|20261123101600||ADT^A04|K002|P|2.5.1\r",
            "MSH|^~\\&|EHR|HOSP|LAB|LAB|20261123101700||ORU^R01|K003|P|2.5.1\r",
        );
        state.paste_from_text(raw, false, &settings);
        assert_eq!(state.doc.len(), 3);
        assert_eq!(state.selected_record, Some(0));

        let ctx = egui::Context::default();
        let key_press = |key: egui::Key, modifiers: egui::Modifiers| egui::RawInput {
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };

        // Shift+Down extends selection from 0 to 0..=1
        let _ = ctx.run(
            key_press(egui::Key::ArrowDown, egui::Modifiers::SHIFT),
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_record_list(ui, &mut state, &settings);
                });
            },
        );
        assert_eq!(
            state.selected_records.iter().copied().collect::<Vec<_>>(),
            vec![0, 1]
        );

        // Ctrl+A selects all visible records
        let _ = ctx.run(key_press(egui::Key::A, egui::Modifiers::COMMAND), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_record_list(ui, &mut state, &settings);
            });
        });
        assert_eq!(
            state.selected_records.iter().copied().collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        // Escape collapses multi-selection back to single active row
        let _ = ctx.run(key_press(egui::Key::Escape, egui::Modifiers::NONE), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_record_list(ui, &mut state, &settings);
            });
        });
        assert_eq!(state.selected_records.len(), 1);
        assert_eq!(state.selected_record, Some(1));

        // Ctrl+D duplicates selected message directly below
        let _ = ctx.run(key_press(egui::Key::D, egui::Modifiers::COMMAND), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_record_list(ui, &mut state, &settings);
            });
        });
        assert_eq!(state.doc.len(), 4);
        assert_eq!(state.selected_record, Some(2));

        // Alt+Up moves selected message up
        let _ = ctx.run(key_press(egui::Key::ArrowUp, egui::Modifiers::ALT), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_record_list(ui, &mut state, &settings);
            });
        });
        assert_eq!(state.selected_record, Some(1));

        // Delete removes selected message
        let _ = ctx.run(key_press(egui::Key::Delete, egui::Modifiers::NONE), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_record_list(ui, &mut state, &settings);
            });
        });
        assert_eq!(state.doc.len(), 3);

        // Guard: when a TextEdit has focus (wants_keyboard_input), Ctrl+A does not select all messages
        state.selected_records.clear();
        state.selected_records.insert(0);
        state.selected_record = Some(0);
        let mut text_buf = String::from("hello");
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let r = ui.text_edit_singleline(&mut text_buf);
                r.request_focus();
            });
        });
        let _ = ctx.run(key_press(egui::Key::A, egui::Modifiers::COMMAND), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.text_edit_singleline(&mut text_buf);
                show_record_list(ui, &mut state, &settings);
            });
        });
        assert_eq!(state.selected_records.len(), 1);
    }

    #[test]
    fn bulk_tcp_append_500_plus_and_row_clicks_do_not_panic() {
        use crate::state::{DataSource, MessagesChangeKind};
        use hl7_core::{Delimiters, Record, RecordFlags, RecordKind, SourceTerminator};

        let mut state = SessionState::new();
        let settings = AppSettings::default();
        let mut recs = Vec::with_capacity(600);
        for i in 0..600 {
            let msg = format!(
                "MSH|^~\\&|EHR|HOSP|LAB|LAB|20261123101500||ADT^A01|TCP{i:04}|P|2.5.1\rPID|1||P{i:04}||DOE^JANE\r"
            );
            recs.push(Record::from_normalized_bytes(
                msg.into_bytes(),
                RecordKind::Msh,
                Delimiters::STANDARD,
                SourceTerminator::Cr,
                RecordFlags::default(),
            ));
        }
        state.append_records(recs, DataSource::TcpIp, &settings);
        state.scroll_to_tail = true;
        state.trigger_messages_change_cue(
            MessagesChangeKind::TcpRx,
            MessagesFlashTarget::RowRange(0..600),
        );

        let ctx = egui::Context::default();
        let mut first_click_pos = egui::pos2(80.0, 120.0);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            crate::ui::theme::apply_design_system(ctx, Some(true));
            egui::SidePanel::left("test_left_pane")
                .default_width(320.0)
                .show(ctx, |ui| {
                    show_record_list(ui, &mut state, &settings);
                    let r = ui.min_rect();
                    first_click_pos = egui::pos2(r.center().x, r.top() + 90.0);
                });
        });

        let click_input =
            |pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers| egui::RawInput {
                modifiers,
                events: vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers,
                }],
                ..Default::default()
            };

        // Simulate Click
        let _ = ctx.run(
            click_input(first_click_pos, true, egui::Modifiers::NONE),
            |ctx| {
                egui::SidePanel::left("test_left_pane")
                    .default_width(320.0)
                    .show(ctx, |ui| {
                        show_record_list(ui, &mut state, &settings);
                    });
            },
        );
        let _ = ctx.run(
            click_input(first_click_pos, false, egui::Modifiers::NONE),
            |ctx| {
                egui::SidePanel::left("test_left_pane")
                    .default_width(320.0)
                    .show(ctx, |ui| {
                        show_record_list(ui, &mut state, &settings);
                    });
            },
        );

        // Simulate Shift+Click slightly lower
        let second_pos = egui::pos2(first_click_pos.x, first_click_pos.y + 48.0);
        let _ = ctx.run(
            click_input(second_pos, true, egui::Modifiers::SHIFT),
            |ctx| {
                egui::SidePanel::left("test_left_pane")
                    .default_width(320.0)
                    .show(ctx, |ui| {
                        show_record_list(ui, &mut state, &settings);
                    });
            },
        );
        let _ = ctx.run(
            click_input(second_pos, false, egui::Modifiers::SHIFT),
            |ctx| {
                egui::SidePanel::left("test_left_pane")
                    .default_width(320.0)
                    .show(ctx, |ui| {
                        show_record_list(ui, &mut state, &settings);
                    });
            },
        );

        // Simulate Ctrl+A
        let _ = ctx.run(
            egui::RawInput {
                modifiers: egui::Modifiers::COMMAND,
                events: vec![egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::SidePanel::left("test_left_pane")
                    .default_width(320.0)
                    .show(ctx, |ui| {
                        show_record_list(ui, &mut state, &settings);
                    });
            },
        );
        assert_eq!(state.selected_records.len(), 600);
        assert!(state.selected_record.is_some_and(|i| i < 600));
    }
}
