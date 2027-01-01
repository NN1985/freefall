//! Hit testing uses the actual paint order and erasures, at the output pixel.
//! The status layer and flattened history never become interactive.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Item(usize),
    Shape(usize),
}

impl Ink {
    pub(crate) fn has_targets(&self) -> bool {
        !self.items.is_empty() || !self.shapes.is_empty()
    }

    pub(crate) fn hit(
        &self,
        point: (i32, i32),
        size: (u32, u32),
        view: Option<View>,
    ) -> Option<Target> {
        let (x, y) = point;
        if x < 0 || y < 0 || x as u32 >= size.0 || y as u32 >= size.1 {
            return None;
        }
        let (view, scale) = self.view_transform(size.0 as i32, size.1 as i32, view);
        let offset = scale.post_translate(-x as f32, -y as f32);
        let probe = Rect::from_xywh(0., 0., 1., 1.)?;
        let mut sample = Pixmap::new(1, 1)?;
        if view.status && self.status.is_some() {
            self.paint_status(&mut sample, -x, -y, size.0 as i32).ok()?;
            if !empty(&sample) {
                return None;
            }
        }
        for (index, item) in self.items.iter().enumerate().rev() {
            let bounds = match item {
                InkItem::Pen(stroke) => stroke.bounds,
                InkItem::Card(card) => card.bounds(),
            };
            if bounds.transform(offset)?.intersect(&probe).is_some() {
                item.paint(&mut sample, offset, self.width, self.height, None)
                    .ok()?;
                if !empty(&sample) {
                    return Some(Target::Item(index));
                }
            }
        }
        if let Some(base) = &self.base_raster {
            draw_raster(&mut sample, base, offset);
            if !empty(&sample) {
                return None;
            }
        }
        for (index, shape) in self.shapes.iter().enumerate().rev() {
            self.draw_shape(&mut sample, offset, shape).ok()?;
            if !empty(&sample) {
                return Some(Target::Shape(index));
            }
        }
        None
    }

    pub(crate) fn dismiss(&mut self, target: Target) -> bool {
        match target {
            Target::Item(index) if index < self.items.len() => {
                self.items.remove(index);
                if index == self.items.len() {
                    self.can_stack = false;
                }
            }
            Target::Shape(index) if index < self.shapes.len() => {
                self.shapes.remove(index);
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn adjacent_stroke_does_not_steal_the_pixel_under_the_pointer() -> Result<()> {
        let mut ink = Ink::new(100, 100);
        for y in [50, 52] {
            ink.apply(&json!({"type":"pen","size":2,"points":[[10,y],[90,y]]}))?;
        }
        assert_eq!(ink.hit((50, 50), (100, 100), None), Some(Target::Item(0)));
        assert_eq!(ink.hit((50, 51), (100, 100), None), Some(Target::Item(1)));
        assert_eq!(ink.hit((50, 53), (100, 100), None), None);
        Ok(())
    }

    #[test]
    fn flattened_ink_and_status_block_hits_on_layers_behind_them() -> Result<()> {
        let mut ink = Ink::new(400, 200);
        ink.set_status("Busy".into(), Tone::Info);
        assert!(!ink.has_targets());
        ink.apply(&json!({"type":"drawing.fill","x":100,"y":10,"width":200,"height":150}))?;
        assert!(ink.has_targets());
        assert_eq!(ink.hit((200, 40), (400, 200), None), None);
        ink.set_status(String::new(), Tone::Info);
        assert_eq!(ink.hit((200, 40), (400, 200), None), Some(Target::Shape(0)));
        ink.apply(&json!({"type":"pen","points":[[150,100],[250,100]]}))?;
        for _ in 0..MAX_VECTOR_ITEMS {
            ink.apply(&json!({"type":"pen","points":[[10,10],[20,20]]}))?;
        }
        assert!(ink.base_raster.is_some());
        assert_eq!(ink.hit((200, 100), (400, 200), None), None);
        assert_eq!(
            ink.hit((200, 110), (400, 200), None),
            Some(Target::Shape(0))
        );
        Ok(())
    }

    #[test]
    fn only_errors_offer_a_close_button_and_only_where_the_status_is_shown() -> Result<()> {
        let mut ink = Ink::new(800, 400);
        ink.set_status("Blocked: sample".into(), Tone::Error);
        assert_eq!(ink.status_close_area(800, None)?, None);
        assert!(!ink.close_status());

        ink.enable_status_close();
        ink.reset();
        ink.set_status("Safety check…".into(), Tone::Warning);
        assert_eq!(ink.status_close_area(800, None)?, None);
        assert!(!ink.close_status());

        for text in [
            "Blocked: sample".to_owned(),
            "Blocked: a long reason ".repeat(12),
        ] {
            ink.set_status(text, Tone::Error);
            let (x, y, w, h) = ink.status_close_area(800, None)?.unwrap();
            assert!(x > 400 && y >= 0 && x + w <= 800 && y + h <= 400);
            let mut pixmap = Pixmap::new(800, 400).unwrap();
            ink.paint(&mut pixmap, 800, 400)?;
            let cross = pixmap
                .pixel((x + w - 27) as u32, (y + h / 2) as u32)
                .unwrap();
            assert!(cross.red() > 200 && cross.blue() > 200);
        }
        let elsewhere = View {
            x: 0.,
            y: 0.,
            width: 800.,
            height: 400.,
            status: false,
        };
        assert_eq!(ink.status_close_area(800, Some(elsewhere))?, None);
        assert!(ink.close_status());
        assert!(ink.is_empty());
        Ok(())
    }

    #[test]
    fn local_dismissal_preserves_relative_positions_and_unrelated_reply_stacking() -> Result<()> {
        let mut ink = Ink::new(640, 360);
        ink.apply(&json!({"type":"pen","points":[[10,10],[50,50]]}))?;
        ink.apply(&json!({"type":"text1","points":[[120,130]],"text":"First line"}))?;
        assert!(ink.dismiss(Target::Item(0)));
        ink.apply(&json!({"type":"text1","points":[[120,165]],"text":"Second line"}))?;
        assert_eq!(ink.items.len(), 1);
        assert!(ink.dismiss(Target::Item(0)));
        ink.apply(&json!({"type":"pen","points":[["+10","+10"],["+20","+20"]]}))?;
        assert_eq!(ink.hit((70, 70), (640, 360), None), Some(Target::Item(0)));
        Ok(())
    }

    #[test]
    fn topmost_hit_maps_from_a_scaled_monitor_and_preserves_the_layer_below() -> Result<()> {
        let mut ink = Ink::new(800, 400);
        ink.apply(&json!({"type":"drawing.fill","x":490,"y":90,"width":40,"height":40}))?;
        ink.apply(&json!({"type":"computer.ink","tool":"pen","points":[[480,100],[550,100]]}))?;
        let view = Some(View {
            x: 400.,
            y: 0.,
            width: 400.,
            height: 400.,
            status: false,
        });
        let hit = |ink: &Ink| ink.hit((200, 150), (800, 600), view);
        assert_eq!(hit(&ink), Some(Target::Item(0)));
        assert_eq!(ink.hit((-2, 150), (800, 600), view), None);
        assert!(ink.dismiss(hit(&ink).unwrap()));
        assert_eq!(hit(&ink), Some(Target::Shape(0)));
        assert!(ink.dismiss(hit(&ink).unwrap()));
        assert!(hit(&ink).is_none() && ink.is_empty());
        assert!(!ink.dismiss(Target::Item(0)));
        Ok(())
    }

    #[test]
    fn clear_and_erased_pixels_do_not_offer_close_buttons() -> Result<()> {
        let mut ink = Ink::new(640, 360);
        ink.apply(&json!({"type":"computer.ink","tool":"pen","points":[[50,100],[250,100]]}))?;
        ink.apply(
            &json!({"type":"computer.ink","tool":"eraser","size":48,"points":[[150,90],[150,110]]}),
        )?;
        assert!(ink.hit((150, 100), (640, 360), None).is_none());
        assert!(ink.hit((60, 100), (640, 360), None).is_some());
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.hit((60, 100), (640, 360), None).is_none());
        ink.apply(&json!({"type":"text1","points":[[120,130]],"text":"Only this reply"}))?;
        let InkItem::Card(card) = &ink.items[0] else {
            panic!()
        };
        let r = card.bounds();
        let point = (r.left() as i32 + 14, r.top() as i32 + 14);
        assert_eq!(ink.hit(point, (640, 360), None), Some(Target::Item(0)));
        Ok(())
    }
}
