//! Compute per-frame rectangles from the panel set.
//!
//! Order in the returned vector is the draw order: left sidebars, right
//! sidebars, main panels, status bar, then the top modal last so it draws on
//! top of everything else.

use ratatui::layout::Rect;

use crate::panel::Constraint;
use crate::panel::PanelId;
use crate::panel::Placement;
use crate::panel::Side;
use crate::runtime::Runtime;

/// One panel's draw geometry for this frame.
pub(super) struct Placed {
    pub id: PanelId,
    pub area: Rect,
    pub focused: bool,
}

/// Compute frame rectangles. Iterates `runtime.panels` so the caller can pass
/// a borrow that doesn't conflict with later mutation.
pub(super) fn compute(runtime: &Runtime, area: Rect) -> Vec<Placed> {
    let mut out = Vec::new();

    let status: Vec<PanelId> = runtime
        .panels
        .iter()
        .filter(|(_, e)| matches!(e.placement, Placement::Status))
        .map(|(id, _)| *id)
        .collect();

    let mut left_widths: Vec<(PanelId, u16)> = Vec::new();
    let mut right_widths: Vec<(PanelId, u16)> = Vec::new();
    for (id, entry) in &runtime.panels {
        if let Placement::Sidebar { side, width } = &entry.placement {
            let w = resolve(width, area.width);
            match side {
                Side::Left => left_widths.push((*id, w)),
                Side::Right => right_widths.push((*id, w)),
            }
        }
    }

    let main: Vec<PanelId> = runtime
        .panels
        .iter()
        .filter(|(_, e)| matches!(e.placement, Placement::Main))
        .map(|(id, _)| *id)
        .collect();

    let top_modal = runtime.modal_stack.last().copied();

    let status_height: u16 = if status.is_empty() { 0 } else { 1 };
    let left_total: u16 = left_widths.iter().map(|(_, w)| *w).sum();
    let right_total: u16 = right_widths.iter().map(|(_, w)| *w).sum();

    let content_height = area.height.saturating_sub(status_height);
    let mut x = area.x;

    for (id, w) in &left_widths {
        out.push(Placed {
            id: *id,
            area: Rect { x, y: area.y, width: *w, height: content_height },
            focused: runtime.focus == Some(*id),
        });
        x = x.saturating_add(*w);
    }

    let mut x = area.x + area.width.saturating_sub(right_total);
    for (id, w) in &right_widths {
        out.push(Placed {
            id: *id,
            area: Rect { x, y: area.y, width: *w, height: content_height },
            focused: runtime.focus == Some(*id),
        });
        x = x.saturating_add(*w);
    }

    let main_x = area.x + left_total;
    let main_w = area.width.saturating_sub(left_total + right_total);
    let n = main.len() as u16;
    if n > 0 {
        let row_h = content_height / n;
        for (i, id) in main.iter().enumerate() {
            let y = area.y + (i as u16) * row_h;
            let h = if i + 1 == main.len() {
                content_height.saturating_sub((i as u16) * row_h)
            } else {
                row_h
            };
            out.push(Placed {
                id: *id,
                area: Rect { x: main_x, y, width: main_w, height: h },
                focused: runtime.focus == Some(*id),
            });
        }
    }

    if let Some(id) = top_modal {
        let modal_w = area.width * 60 / 100;
        let modal_h = area.height * 60 / 100;
        let mx = area.x + (area.width - modal_w) / 2;
        let my = area.y + (area.height - modal_h) / 2;
        out.push(Placed {
            id,
            area: Rect { x: mx, y: my, width: modal_w, height: modal_h },
            focused: true,
        });
    }

    if !status.is_empty() {
        let y = area.y + area.height - status_height;
        for id in &status {
            out.push(Placed {
                id: *id,
                area: Rect { x: area.x, y, width: area.width, height: status_height },
                focused: runtime.focus == Some(*id),
            });
        }
    }

    out
}

fn resolve(c: &Constraint, total: u16) -> u16 {
    match c {
        Constraint::Percent(p) => total * (*p).min(100) / 100,
        Constraint::Length(l) => (*l).min(total),
    }
}
