//! Render: a GPU-agnostic display list the iPad shell draws with Metal.

pub mod encode;

#[derive(Debug, Clone, PartialEq)]
pub enum Primitive {
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rgba: u32,
    },
    GlyphRun {
        x: f32,
        y: f32,
        text: String,
        rgba: u32,
    },
    Caret {
        x: f32,
        y: f32,
        h: f32,
        rgba: u32,
    },
}

/// A frame's worth of draw primitives, in paint order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    items: Vec<Primitive>,
}

impl DisplayList {
    pub fn push(&mut self, p: Primitive) {
        self.items.push(p);
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn clear(&mut self) {
        self.items.clear();
    }
    pub fn iter(&self) -> impl Iterator<Item = &Primitive> {
        self.items.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_paint_order() {
        let mut dl = DisplayList::default();
        dl.push(Primitive::Rect {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            rgba: 0x282a36ff,
        });
        dl.push(Primitive::Caret {
            x: 1.0,
            y: 0.0,
            h: 10.0,
            rgba: 0xf8f8f2ff,
        });
        assert_eq!(dl.len(), 2);
        assert!(matches!(dl.iter().next(), Some(Primitive::Rect { .. })));
        dl.clear();
        assert!(dl.is_empty());
    }
}
