use super::*;

const DESKTOP_WIDTH: i32 = 900;
const CHARS_PER_SECOND: f64 = 90.0;
const MAX_REVEAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
struct LineSchedule {
    start: Instant,
    end: Instant,
}

pub(super) struct Card {
    anchor: Point,
    last_input_y: f64,
    size: f32,
    pad_y: f32,
    color: Color,
    area: TextArea,
    lines: Vec<ShapedLine>,
    reveal: Vec<LineSchedule>,
    width: f32,
    placement: Transform,
    above: Vec<Rect>,
    erasers: Vec<Eraser>,
    is_reply: bool,
}

impl Card {
    fn new(anchor: Point, size: f32, padding: f32, color: Color, area: TextArea) -> Self {
        Self {
            anchor,
            last_input_y: anchor.1,
            size,
            pad_y: (size * padding).round(),
            color,
            area,
            lines: vec![],
            reveal: vec![],
            width: 0.0,
            placement: Transform::identity(),
            above: Vec::new(),
            erasers: Vec::new(),
            is_reply: true,
        }
    }

    pub(super) fn is_reply(&self) -> bool {
        self.is_reply
    }

    #[cfg(target_os = "linux")]
    pub(super) fn diagram_label(
        text: &str,
        color: Color,
        area: Rect,
        scale: f32,
    ) -> Result<Option<Self>> {
        // Shape at the same readable desktop size as X11 callouts, then place
        // the whole card (including shadow) in the box in video coordinates.
        let width = (area.width() / scale).min(480.) as i32;
        let height = (area.height() / scale) as i32;
        let mut card = Self::new((0., 0.), 17., 0.5, color, (0, 0, width, height));
        card.is_reply = false;
        card.shape(text.trim(), false)?;
        // Leave prose and anything that would shrink below 12 desktop
        // pixels to the floating reply window.
        if card.lines.len() > 2 || card.size * card.placement.sx < 12. {
            return Ok(None);
        }
        let scale = scale * card.placement.sx;
        let w = card.total_width() * scale;
        let h = (card.height(card.lines.len()) + shadow_depth(card.size)) * scale;
        card.placement = Transform::from_translate(
            area.left() + (area.width() - w) / 2.,
            area.top() + (area.height() - h) / 2.,
        )
        .pre_scale(scale, scale);
        Ok(Some(card))
    }

    fn pad_x(&self) -> f32 {
        (self.size * 0.76).round()
    }

    fn line_height(&self) -> f32 {
        (self.size * 1.36).ceil().max(self.size + 1.0)
    }

    fn height(&self, count: usize) -> f32 {
        self.line_height() * count as f32 + 2.0 * self.pad_y
    }

    fn total_width(&self) -> f32 {
        self.width + 2.0 * self.pad_x()
    }

    fn place(&mut self) {
        let (left, top, w, h) = self.area;
        let (left, top, w, h) = (left as f32, top as f32, w as f32, h as f32);
        let width = self.total_width();
        let height = self.height(self.lines.len()) + shadow_depth(self.size);
        let room = if self.lines.len() == 1 {
            (h - (self.anchor.1 as f32 - top)).max(20.0).min(h)
        } else {
            h
        };
        let scale = 1.0_f32.min(room / height).min(w / width);
        let x = (self.anchor.0.round() as f32 - left - self.pad_x() * scale)
            .min(w - width * scale)
            .max(0.0);
        let y = (self.anchor.1.round() as f32 - top)
            .min(h - height * scale)
            .max(0.0);
        self.placement = Transform::from_translate(left + x, top + y).pre_scale(scale, scale);
    }

    pub(super) fn bounds(&self) -> Rect {
        let bottom = self.placement.ty
            + (self.height(self.lines.len()) + shadow_depth(self.size)) * self.placement.sy;
        let left = self.placement.tx.floor();
        let top = self.placement.ty.floor();
        let right = self.right().ceil().max(left + 1.0);
        let bottom = bottom.ceil().max(top + 1.0);
        Rect::from_ltrb(left, top, right, bottom).expect("non-empty card bounds")
    }

    pub(super) fn text_bottom(&self) -> f32 {
        // Bottom edge of the line box, excluding bottom padding.
        self.placement.ty + (self.height(self.lines.len()) - self.pad_y) * self.placement.sy
    }

    fn grazes(&self, bottom: f32) -> bool {
        let y = self.placement.ty;
        y < bottom && y + self.pad_y * self.placement.sy >= bottom
    }

    fn accepts(&self, other: &Self) -> bool {
        let bottom = self.placement.ty + self.height(self.lines.len()) * self.placement.sy;
        let next = self.last_input_y + 1.8 * f64::from(self.line_height());
        self.color == other.color
            && self.area == other.area
            && (self.size - other.size).abs() <= self.size * 0.25
            && other.anchor.1 > self.last_input_y
            && other.anchor.1 <= f64::from(bottom).max(next)
            && self.placement.tx < other.right()
            && other.placement.tx < self.right()
    }

    fn right(&self) -> f32 {
        self.placement.tx + self.total_width() * self.placement.sx
    }

    pub(super) fn eraser_count(&self) -> usize {
        self.erasers.len()
    }

    fn shape(&mut self, text: &str, animate: bool) -> Result<()> {
        let (_, _, w, h) = self.area;
        let available = (w - 2 * self.pad_x() as i32).max(1);
        let compact_wrap = if w >= DESKTOP_WIDTH {
            available.min((w as f32 * 0.42) as i32).max(1)
        } else {
            available
        };
        let mut shaped = shape_lines(text, f64::from(self.size), compact_wrap, animate)?;
        // Widen very long standalone replies instead of crushing them into a narrow column.
        if self.lines.is_empty()
            && compact_wrap < available
            && self.height(shaped.lines.len()) + shadow_depth(self.size) > h as f32
        {
            shaped = shape_lines(text, f64::from(self.size), available, animate)?;
        }
        self.width = self.width.max(shaped.width);
        self.lines.extend(shaped.lines);
        self.place();
        Ok(())
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn finish_reveal(&mut self) {
        self.reveal.clear();
        for line in &mut self.lines {
            line.clusters.clear();
        }
    }

    fn schedule_reveal(&mut self, from: usize, now: Instant) {
        self.reveal.resize(
            self.lines.len(),
            LineSchedule {
                start: now,
                end: now,
            },
        );
        // Keep lines that have already started revealing untouched so visible glyphs never jump back.
        let retime_from = self.reveal[..from].partition_point(|s| s.start < now);
        let mut cursor = if retime_from == 0 {
            now
        } else {
            self.reveal[retime_from - 1].end.max(now)
        };
        let pending_lines = &self.lines[retime_from..];
        let total_clusters: usize = pending_lines.iter().map(|line| line.clusters.len()).sum();
        if total_clusters <= 1 {
            for schedule in &mut self.reveal[retime_from..] {
                *schedule = LineSchedule {
                    start: cursor,
                    end: cursor,
                };
            }
            return;
        }
        let deadline = now + MAX_REVEAL;
        let budget = deadline.saturating_duration_since(cursor);
        let rate = if budget.is_zero() {
            f64::INFINITY
        } else {
            CHARS_PER_SECOND.max(total_clusters as f64 / budget.as_secs_f64())
        };
        for (line, schedule) in pending_lines.iter().zip(&mut self.reveal[retime_from..]) {
            let start = cursor;
            if !line.clusters.is_empty() && rate.is_finite() {
                cursor += Duration::from_secs_f64(line.clusters.len() as f64 / rate);
            }
            *schedule = LineSchedule { start, end: cursor };
        }
    }

    pub(super) fn reveal_end(&self, now: Instant) -> Option<Instant> {
        let end = self.reveal.last()?.end;
        (now < end).then_some(end)
    }

    fn line_reveal(&self, index: usize, now: Option<Instant>) -> LineReveal {
        let Some(now) = now else {
            return LineReveal::All;
        };
        let Some(&schedule) = self.reveal.get(index) else {
            return LineReveal::All;
        };
        if now >= schedule.end {
            return LineReveal::All;
        }
        if now <= schedule.start {
            return LineReveal::None;
        }
        let clusters = &self.lines[index].clusters;
        if clusters.is_empty() {
            return LineReveal::All;
        }
        let total = schedule
            .end
            .saturating_duration_since(schedule.start)
            .as_secs_f64();
        if total <= 0.0 {
            return LineReveal::All;
        }
        let elapsed = now.saturating_duration_since(schedule.start).as_secs_f64();
        let progress = (elapsed / total).clamp(0.0, 1.0);
        let visible = (progress * clusters.len() as f64).floor() as usize;
        if visible == 0 {
            LineReveal::None
        } else if visible >= clusters.len() {
            LineReveal::All
        } else {
            LineReveal::UpToStart(clusters[visible - 1])
        }
    }

    fn paint_background_only(&self, pixmap: &mut Pixmap, transform: Transform) {
        let placed = transform.pre_concat(self.placement);
        let width = self.total_width();
        let height = self.height(self.lines.len());
        draw_background(
            pixmap,
            placed,
            width,
            height,
            self.size * 1.04,
            shadow_depth(self.size),
            self.color.label_background(),
        );
        if !self.above.is_empty() {
            let canvas =
                Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32).unwrap();
            let clear = Paint {
                blend_mode: BlendMode::Clear,
                anti_alias: false,
                ..Paint::default()
            };
            for above in &self.above {
                if self.grazes(above.bottom())
                    && let Some(rect) = above
                        .transform(transform)
                        .and_then(|r| r.intersect(&canvas))
                        .and_then(|r| r.round_out())
                    && let Some(rect) = Rect::from_xywh(
                        rect.left() as f32,
                        rect.top() as f32,
                        rect.width() as f32,
                        rect.height() as f32,
                    )
                {
                    pixmap.fill_rect(rect, &clear, Transform::identity(), None);
                }
            }
        }
    }

    fn paint_inner(
        &self,
        pixmap: &mut Pixmap,
        transform: Transform,
        now: Option<Instant>,
    ) -> Result<()> {
        let placed = transform.pre_concat(self.placement);
        let width = self.total_width();
        let height = self.height(self.lines.len());
        self.paint_background_only(pixmap, transform);
        let reveals: Vec<LineReveal> = if let Some(t) = now
            && self.reveal_end(t).is_some()
        {
            (0..self.lines.len())
                .map(|i| self.line_reveal(i, Some(t)))
                .collect()
        } else {
            Vec::new()
        };
        draw_shaped_lines(
            pixmap,
            placed,
            &TextLayout {
                lines: &self.lines,
                reveals: (!reveals.is_empty()).then_some(reveals.as_slice()),
                pad_x: self.pad_x(),
                pad_y: self.pad_y,
                line_height: self.line_height(),
                box_w: width,
                box_h: height,
                color: self.color,
            },
        )?;
        for eraser in &self.erasers {
            eraser.apply(pixmap, transform, true);
        }
        Ok(())
    }

    pub(super) fn paint(
        &self,
        pixmap: &mut Pixmap,
        transform: Transform,
        now: Option<Instant>,
    ) -> Result<()> {
        if self.above.is_empty() && self.erasers.is_empty() {
            return self.paint_inner(pixmap, transform, now);
        }
        let canvas =
            Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32).unwrap();
        let Some(out_bounds) = self
            .bounds()
            .transform(transform)
            .and_then(|r| r.intersect(&canvas))
            .and_then(|r| r.round_out())
        else {
            return Ok(());
        };
        let mut scratch = Pixmap::new(out_bounds.width(), out_bounds.height())
            .context("Failed to allocate card buffer")?;
        let local = transform.post_translate(-out_bounds.left() as f32, -out_bounds.top() as f32);
        self.paint_inner(&mut scratch, local, now)?;
        pixmap.draw_pixmap(
            out_bounds.left(),
            out_bounds.top(),
            scratch.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
        Ok(())
    }

    pub(super) fn coverage(&self) -> Result<Pixmap> {
        let bounds = self.bounds();
        let mut mask = Pixmap::new(bounds.width() as u32, bounds.height() as u32)
            .context("Failed to allocate reply coverage")?;
        let offset = Transform::from_translate(-bounds.left(), -bounds.top());
        // Padded glyphs are inside the background. Hard edges keep repeated erasures
        // from retriggering speech clears on partially transparent fringe pixels.
        self.paint_background_only(&mut mask, offset);
        for existing in &self.erasers {
            existing.apply(&mut mask, offset, false);
        }
        Ok(mask)
    }

    pub(super) fn erase(&mut self, points: &[Point], eraser: &Eraser) -> Result<EraseOutcome> {
        let bounds = self.bounds();
        let radius = eraser.width / 2.0 + 1.0;
        let target = bounds
            .outset(radius, radius)
            .context("Invalid eraser bounds")?;
        if !intersects(points, target) {
            return Ok(EraseOutcome::Missed);
        }
        let mut check = self.coverage()?;
        let offset = Transform::from_translate(-bounds.left(), -bounds.top());
        if !eraser.erase_region(&mut check, offset, false) {
            return Ok(EraseOutcome::Missed);
        }
        self.erasers.push(eraser.clone());
        if empty(&check) {
            Ok(EraseOutcome::Cleared)
        } else {
            Ok(EraseOutcome::Partial)
        }
    }
}

pub(super) fn intersects(points: &[Point], rect: Rect) -> bool {
    let segment = |(x, y): Point, (u, v): Point| {
        let (mut enter, mut exit) = (0.0_f64, 1.0_f64);
        for (start, delta, low, high) in [
            (x, u - x, rect.left(), rect.right()),
            (y, v - y, rect.top(), rect.bottom()),
        ] {
            let (lo, hi) = (f64::from(low) - start, f64::from(high) - start);
            if delta == 0.0 {
                if lo > 0.0 || hi < 0.0 {
                    return false;
                }
            } else {
                let (a, b) = (lo / delta, hi / delta);
                enter = enter.max(a.min(b));
                exit = exit.min(a.max(b));
            }
        }
        enter <= exit
    };
    match points {
        [point] => segment(*point, *point),
        _ => points.windows(2).any(|p| segment(p[0], p[1])),
    }
}

impl Ink {
    pub(super) fn add_card(
        &mut self,
        anchor: Point,
        size: f64,
        color: Color,
        text: &str,
        now: Option<Instant>,
    ) -> Result<()> {
        ensure!(!text.trim().is_empty(), "Empty ink text");
        // Desktop ink uses 720p coordinates for a 1080p reference display.
        let (size, padding) = if self.width >= DESKTOP_WIDTH {
            (size * (2.0 / 3.0), 0.5)
        } else {
            (size, 0.43)
        };
        let size = (size as f32)
            .min(self.width.min(self.height) as f32 / 2.0)
            .max(1.0);
        let mut new = Card::new(anchor, size, padding, color, self.text_area(anchor));
        new.shape(text, now.is_some())?;
        if self.can_stack
            && let Some(InkItem::Card(card)) = self.items.last_mut()
            && card.erasers.is_empty()
            && card.accepts(&new)
        {
            let old_len = card.lines.len();
            if card.size != size {
                card.shape(text, now.is_some())?;
            } else {
                card.width = card.width.max(new.width);
                card.lines.append(&mut new.lines);
                card.place();
            }
            if let Some(now) = now {
                card.schedule_reveal(old_len, now);
            }
            card.last_input_y = anchor.1;
        } else {
            if let Some(now) = now {
                new.schedule_reveal(0, now);
            }
            for item in &self.items {
                if let InkItem::Card(card) = item {
                    let bottom = card.text_bottom();
                    if new.grazes(bottom) {
                        let bounds = card.bounds();
                        if new.placement.tx < bounds.right()
                            && bounds.left() < new.right()
                            && let Some(area) =
                                Rect::from_ltrb(bounds.left(), bounds.top(), bounds.right(), bottom)
                            && !new.above.contains(&area)
                        {
                            new.above.push(area);
                        }
                    }
                }
            }
            self.items.push(InkItem::Card(new));
        }
        Ok(())
    }
}
