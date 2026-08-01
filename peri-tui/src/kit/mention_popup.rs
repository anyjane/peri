//! MentionPopup：@ 提及补全弹窗。
//!
//! MentionPopup：输入区本地 owner，自己处理方向键/确认/取消，
//! 通过回调把选择结果反馈给 InputArea。

use std::sync::{Arc, Mutex};

use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;

use ratatui_kit::prelude::Atom;
use ratatui_kit::{
    crossterm::event::{Event, KeyCode, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        style::{Style, Stylize},
        text::Line,
        widgets::{Block, Borders, Paragraph},
    },
};

use crate::i18n;
use crate::kit::atoms::MENTION_SELECTED_INDEX;
use crate::kit::inline_nav::{
    InlineNavAction, clamp_selection, classify_inline_nav, next_selection, previous_selection,
};
use crate::kit::list_nav::scroll_start_for_selected;
use fluent_bundle::FluentValue;
use peri_theme::atoms::THEME_ATOM;

#[derive(Props)]
pub struct MentionPopupProps {
    pub prefix: String,
    pub items: Vec<String>,
    pub on_select: Arc<Mutex<Handler<'static, String>>>,
    pub on_cancel: Arc<Mutex<Handler<'static, ()>>>,
    /// 选中索引所在 atom（`@` → `&MENTION_SELECTED_INDEX`，`$` → `&DOLLAR_SELECTED_INDEX`）。
    pub selected_index: &'static Atom<usize>,
}

impl Default for MentionPopupProps {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            items: Vec::new(),
            on_select: Default::default(),
            on_cancel: Default::default(),
            selected_index: &MENTION_SELECTED_INDEX,
        }
    }
}

#[component]
pub fn MentionPopup(props: &MentionPopupProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let selection = hooks.use_atom(props.selected_index);

    let mut filtered: Vec<String> = if props.prefix.is_empty() {
        props.items.iter().take(20).cloned().collect()
    } else {
        let matcher = SkimMatcherV2::default();
        let query = props.prefix.to_lowercase();
        let mut scored: Vec<(i64, &String)> = props
            .items
            .iter()
            .filter_map(|item| {
                let score = matcher.fuzzy_match(item, &query)?;
                Some((score, item))
            })
            .collect();
        // 按分数降序排列
        scored.sort_by_key(|b| std::cmp::Reverse(b.0));
        scored
            .into_iter()
            .take(20)
            .map(|(_, item)| item.clone())
            .collect()
    };
    // `..` 常驻弹窗：过滤时也不丢上级导航条目（@ 逐层浏览场景；$ 列表不含 .. 不受影响）
    if !filtered.iter().any(|i| i == "..") && props.items.iter().any(|i| i == "..") {
        filtered.insert(0, "..".to_string());
        filtered.truncate(20);
    }

    let item_count = filtered.len();
    let filtered_for_handler = filtered.clone();
    let on_select = Arc::clone(&props.on_select);
    let on_cancel = Arc::clone(&props.on_cancel);

    hooks.use_event_handler(EventScope::Current, EventPriority::Normal, move |event| {
        let Event::Key(key) = event else {
            return EventResult::Ignored;
        };
        if key.kind != KeyEventKind::Press {
            return EventResult::Ignored;
        }
        // Tab = 确认选择（同 Enter），便于目录浏览时快速进入/选中
        if key.code == KeyCode::Tab {
            let selected = {
                let sel_idx = clamp_selection(*selection.read(), item_count);
                filtered_for_handler.get(sel_idx).cloned()
            };
            if let Some(item) = selected {
                let mut on_select = on_select.lock().expect("MentionPopup on_select poisoned");
                (*on_select)(item);
            } else {
                let mut on_cancel = on_cancel.lock().expect("MentionPopup on_cancel poisoned");
                (*on_cancel)(());
            }
            return EventResult::Consumed;
        }

        match classify_inline_nav(&key) {
            Some(InlineNavAction::MoveUp) => {
                let mut s = selection.write();
                *s = previous_selection(*s);
                EventResult::Consumed
            }
            Some(InlineNavAction::MoveDown) => {
                let mut s = selection.write();
                *s = next_selection(*s, item_count);
                EventResult::Consumed
            }
            Some(InlineNavAction::Confirm) => {
                let selected = {
                    let sel_idx = clamp_selection(*selection.read(), item_count);
                    filtered_for_handler.get(sel_idx).cloned()
                };
                if let Some(item) = selected {
                    let mut on_select = on_select.lock().expect("MentionPopup on_select poisoned");
                    (*on_select)(item);
                } else {
                    let mut on_cancel = on_cancel.lock().expect("MentionPopup on_cancel poisoned");
                    (*on_cancel)(());
                }
                EventResult::Consumed
            }
            Some(InlineNavAction::Cancel) => {
                let mut on_cancel = on_cancel.lock().expect("MentionPopup on_cancel poisoned");
                (*on_cancel)(());
                EventResult::Consumed
            }
            None => EventResult::Ignored,
        }
    });

    let state = THEME_ATOM.state();
    let guard = state.read();
    let popup_tokens = &guard.component.popup;
    let semantic = guard.semantic;
    let sel_idx = clamp_selection(*selection.read(), item_count);
    // 视口滚动：弹窗高度 = inline_height，边框上下 2 + 标题 1 = 3 行开销；
    // 条目超出可见行时选中项跟随滚动（仿 ThreadBrowser scroll_start_for_selected）。
    let inline_height = popup_tokens.inline_height;
    let visible_items = (inline_height.saturating_sub(3) as usize).max(1);
    let scroll_start = scroll_start_for_selected(sel_idx, item_count, visible_items);
    let window_end = (scroll_start + visible_items).min(filtered.len());
    let display_lines: Vec<Line<'_>> = filtered[scroll_start..window_end]
        .iter()
        .enumerate()
        .map(|(i, item)| {
            if scroll_start + i == sel_idx {
                Line::from(format!("> {}", item))
                    .fg(popup_tokens.selected_fg)
                    .bold()
            } else {
                Line::from(format!("  {}", item)).fg(semantic.text.primary)
            }
        })
        .collect();

    let empty = display_lines.is_empty();
    let popup_block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::new().fg(popup_tokens.border))
        .title_top(
            Line::from(i18n::tr_args(
                "mention-popup-title",
                &[("name".to_string(), FluentValue::from(props.prefix.as_str()))],
            ))
            .fg(popup_tokens.action_primary)
            .bold(),
        );

    let text_render = if empty {
        Paragraph::new(Line::from(i18n::tr("common-no-matches")).fg(semantic.text.muted))
    } else {
        Paragraph::new(ratatui::text::Text::from(display_lines))
    }
    .block(popup_block);

    element!(
        View(
            flex_direction: Direction::Vertical,
            width: Constraint::Fill(1),
            height: Constraint::Length(THEME_ATOM.state().read().component.popup.inline_height),
        ) {
            Text(text: text_render)
        }
    )
}
