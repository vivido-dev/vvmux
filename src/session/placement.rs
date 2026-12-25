//! Where one client's terminal shows the layout that every client shares.
//!
//! A pane has one size, so all clients see the same layout. Each draws its own tab list, though,
//! and may hide it or keep it on another side, so the panes start at a different cell on each
//! terminal. Everything that crosses between layout and terminal coordinates goes through
//! [`Placement`]: composed cells, pointer events, media nodes, and screenshot crops.

// Rust guideline compliant 2026-10-07

use vivid_sdk::presenter::{BridgeClipRect, BridgeNode, BridgeSurface, DisplayMetrics};

use crate::layout::Rect;
use crate::region::{FIXED_ONE, FixedRect, from_cells, intersect};
use crate::screen::ScreenBuffer;

/// One terminal's view of the shared layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Placement {
    /// Cells to add to a layout column to find it on this terminal.
    dx: i32,
    /// Cells to add to a layout row to find it on this terminal.
    dy: i32,
    /// The part of the layout this terminal has room for, in terminal coordinates.
    visible: Rect,
}

impl Placement {
    /// Place a layout whose panes fill `layout` on a terminal whose tab list leaves `area`.
    pub(super) fn new(layout: Rect, area: Rect) -> Self {
        Self {
            dx: i32::from(area.x) - i32::from(layout.x),
            dy: i32::from(area.y) - i32::from(layout.y),
            visible: Rect {
                width: area.width.min(layout.width),
                height: area.height.min(layout.height),
                ..area
            },
        }
    }

    /// The part of the layout this terminal has room for, in terminal coordinates.
    pub(super) fn visible(self) -> Rect {
        self.visible
    }

    /// The size a layout-coordinate screen needs to cover a `columns` x `rows` terminal.
    pub(super) fn canvas_size(self, columns: u16, rows: u16) -> (u16, u16) {
        (
            offset(columns, -self.dx).max(1),
            offset(rows, -self.dy).max(1),
        )
    }

    /// Turn a screen drawn in layout coordinates into this terminal's `columns` x `rows` screen.
    pub(super) fn show(self, canvas: ScreenBuffer, columns: u16, rows: u16) -> ScreenBuffer {
        if self.dx == 0 && self.dy == 0 {
            return canvas;
        }
        let mut screen = ScreenBuffer::new(columns, rows);
        for y in 0..canvas.rows {
            let Some(row) = shifted(y, self.dy).filter(|row| *row < rows) else {
                continue;
            };
            for x in 0..canvas.columns {
                let Some(column) = shifted(x, self.dx).filter(|column| *column < columns) else {
                    continue;
                };
                let from = usize::from(y) * usize::from(canvas.columns) + usize::from(x);
                let to = usize::from(row) * usize::from(columns) + usize::from(column);
                screen.cells[to].clone_from(&canvas.cells[from]);
            }
        }
        screen.cursor = canvas
            .cursor
            .and_then(|(x, y)| Some((shifted(x, self.dx)?, shifted(y, self.dy)?)));
        screen
    }

    /// The layout cell under a terminal cell, held at the layout's edge when there is none.
    pub(super) fn cell_in_layout(self, x: u16, y: u16) -> (u16, u16) {
        (offset(x, -self.dx), offset(y, -self.dy))
    }

    /// The layout pixel under a terminal pixel, held at the layout's edge when there is none.
    pub(super) fn pixel_in_layout(self, x: u16, y: u16, display: DisplayMetrics) -> (u16, u16) {
        (
            offset(x, -self.dx * i32::from(display.cell_width)),
            offset(y, -self.dy * i32::from(display.cell_height)),
        )
    }

    /// A layout rectangle on this terminal, or `None` when all of it is out of view.
    pub(super) fn rect_on_terminal(self, rect: Rect) -> Option<Rect> {
        let left = (i32::from(rect.x) + self.dx).max(i32::from(self.visible.x));
        let top = (i32::from(rect.y) + self.dy).max(i32::from(self.visible.y));
        let right = (i32::from(rect.x) + i32::from(rect.width) + self.dx)
            .min(i32::from(self.visible.x) + i32::from(self.visible.width));
        let bottom = (i32::from(rect.y) + i32::from(rect.height) + self.dy)
            .min(i32::from(self.visible.y) + i32::from(self.visible.height));
        let rect = Rect {
            x: u16::try_from(left).ok()?,
            y: u16::try_from(top).ok()?,
            width: u16::try_from(right - left).ok()?,
            height: u16::try_from(bottom - top).ok()?,
        };
        (rect.width > 0 && rect.height > 0).then_some(rect)
    }

    /// Media nodes projected for the layout, moved to and clipped to this terminal's panes.
    ///
    /// A node that is entirely out of view is left out, as one hidden behind another pane is.
    pub(super) fn nodes_on_terminal(self, nodes: &[BridgeNode]) -> Vec<BridgeNode> {
        let Some(visible) = from_cells(self.visible) else {
            return Vec::new();
        };
        let (dx, dy) = (
            i64::from(self.dx) * FIXED_ONE,
            i64::from(self.dy) * FIXED_ONE,
        );
        nodes
            .iter()
            .filter_map(|node| {
                let mut node = node.clone();
                node.x = node.x.checked_add(dx)?;
                node.y = node.y.checked_add(dy)?;
                let clip = intersect(
                    FixedRect::new(
                        node.clip.x.checked_add(dx)?,
                        node.clip.y.checked_add(dy)?,
                        node.clip.width,
                        node.clip.height,
                    )?,
                    visible,
                )?;
                node.clip = BridgeClipRect {
                    x: clip.x,
                    y: clip.y,
                    width: clip.width,
                    height: clip.height,
                };
                Some(node)
            })
            .collect()
    }

    /// Projected surfaces with their overlay windows moved to where this terminal shows the pane.
    ///
    /// `display` supplies the cell pixels the windows were projected with.
    pub(super) fn surfaces_on_terminal(
        self,
        surfaces: &[BridgeSurface],
        display: DisplayMetrics,
    ) -> Vec<BridgeSurface> {
        let dx = i64::from(self.dx) * i64::from(display.cell_width.max(1));
        let dy = i64::from(self.dy) * i64::from(display.cell_height.max(1));
        surfaces
            .iter()
            .cloned()
            .map(|mut surface| {
                if let Some(window) = &mut surface.overlay_window {
                    window.x = window.x.saturating_add(dx);
                    window.y = window.y.saturating_add(dy);
                    window.offset_x = window.offset_x.saturating_add(dx);
                    window.offset_y = window.offset_y.saturating_add(dy);
                }
                surface
            })
            .collect()
    }
}

/// `value` moved by `by`, held inside the coordinate range.
fn offset(value: u16, by: i32) -> u16 {
    u16::try_from((i32::from(value) + by).max(0)).unwrap_or(u16::MAX)
}

/// `value` moved by `by`, or `None` when that leaves the coordinate range.
fn shifted(value: u16, by: i32) -> Option<u16> {
    u16::try_from(i32::from(value) + by).ok()
}

#[cfg(test)]
mod tests {
    use vivid_sdk::presenter::{BridgeOverlayWindow, BridgeSourceDescriptor, BridgeSurfaceKey};

    use super::*;
    use crate::tab_view::TabView;

    const DISPLAY: DisplayMetrics = DisplayMetrics {
        columns: 100,
        rows: 30,
        cell_width: 8,
        cell_height: 16,
    };

    fn placement(layout: TabView, own: TabView) -> Placement {
        Placement::new(layout.content_area(100, 30), own.content_area(100, 30))
    }

    fn node(rect: Rect) -> BridgeNode {
        let rect = from_cells(rect).unwrap();
        BridgeNode {
            producer: 1,
            node: 1,
            fragment: 0,
            surface: BridgeSurfaceKey {
                producer: 1,
                context: 1,
                surface: 1,
            },
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            z_index: 0,
            visible: true,
            clip: BridgeClipRect {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            },
        }
    }

    const fn rect(x: u16, y: u16, width: u16, height: u16) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn the_same_view_changes_nothing() {
        for view in [
            TabView::Bottom,
            TabView::Top,
            TabView::Left,
            TabView::Right,
            TabView::Hidden,
        ] {
            let same = placement(view, view);
            let pane = view.content_area(100, 30);
            assert_eq!(same.canvas_size(100, 30), (100, 30));
            assert_eq!(same.cell_in_layout(40, 12), (40, 12));
            assert_eq!(same.pixel_in_layout(321, 199, DISPLAY), (321, 199));
            assert_eq!(same.rect_on_terminal(pane), Some(pane));
            assert_eq!(same.nodes_on_terminal(&[node(pane)]), [node(pane)]);
        }
    }

    #[test]
    fn a_pointer_and_the_cell_under_it_agree() {
        // The layout keeps 24 columns for a left sidebar; this terminal has a tab bar on top.
        let moved = placement(TabView::Left, TabView::Top);
        let (columns, rows) = moved.canvas_size(100, 30);
        let mut canvas = ScreenBuffer::new(columns, rows);
        canvas.draw_text(30, 5, "x", crate::screen::TextStyle::indexed(7, 0));
        canvas.cursor = Some((30, 5));
        let screen = moved.show(canvas, 100, 30);
        assert_eq!((screen.columns, screen.rows), (100, 30));
        assert_eq!(screen.cursor, Some((6, 6)));
        assert_eq!(screen.cells[6 * 100 + 6].ch, 'x');
        assert_eq!(moved.cell_in_layout(6, 6), (30, 5));
        assert_eq!(
            moved.pixel_in_layout(6 * 8 + 3, 6 * 16 + 9, DISPLAY),
            (243, 89)
        );
    }

    #[test]
    fn media_moves_with_its_pane_and_stops_at_the_tab_list() {
        // The layout is all pane area; this terminal gives 24 columns to a left sidebar.
        let moved = placement(TabView::Hidden, TabView::Left);
        let shown = moved.nodes_on_terminal(&[
            node(rect(10, 4, 20, 5)),
            node(rect(60, 4, 40, 5)),
            node(rect(90, 4, 10, 5)),
        ]);
        assert_eq!(shown.len(), 2, "a node past the edge is not shown");
        assert_eq!(shown[0], node(rect(34, 4, 20, 5)));
        // The picture keeps its size, so it is cut rather than squeezed.
        assert_eq!(shown[1].width, 40 * FIXED_ONE);
        assert_eq!(shown[1].clip.x, 84 * FIXED_ONE);
        assert_eq!(shown[1].clip.width, 16 * FIXED_ONE);

        assert_eq!(
            moved.rect_on_terminal(rect(60, 4, 40, 5)),
            Some(rect(84, 4, 16, 5))
        );
        assert_eq!(moved.rect_on_terminal(rect(90, 4, 10, 5)), None);
    }

    #[test]
    fn an_overlay_window_moves_by_whole_cells() {
        let surface = BridgeSurface {
            key: BridgeSurfaceKey {
                producer: 1,
                context: 1,
                surface: 1,
            },
            logical_width: 10,
            logical_height: 10,
            capture_policy: 0,
            descriptor: BridgeSourceDescriptor {
                role: 0,
                title: String::new(),
                content_revision: 0,
                semantic_availability: 0,
                locator: String::new(),
            },
            overlay_window: Some(BridgeOverlayWindow {
                parent: None,
                min_width: 1,
                min_height: 1,
                offset_x: 80,
                offset_y: 64,
                generation: 1,
                revision: 1,
                x: 92,
                y: 84,
                width: 10,
                height: 10,
                mode: 0,
                visible: true,
            }),
            overlay_layouts: Vec::new(),
        };
        let moved = placement(TabView::Hidden, TabView::Left);
        let window = moved.surfaces_on_terminal(&[surface], DISPLAY)[0]
            .overlay_window
            .unwrap();
        // 24 columns of 8 pixels. The producer's own coordinates are what is left after the
        // offset is taken away, and those must not change.
        assert_eq!((window.x, window.offset_x), (92 + 192, 80 + 192));
        assert_eq!((window.y, window.offset_y), (84, 64));
    }
}
