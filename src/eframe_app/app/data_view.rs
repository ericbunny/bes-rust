use std::{ops::Range, time::Duration};

use eframe::egui::{
    self, Align2, Color32, FontId, Rect, RichText, ScrollArea, Sense, TextStyle, Vec2,
};

use super::{
    ASCII_CELL_WIDTH, BesApp, DisplayMode, GrayscaleCacheKey, GrayscaleOverviewKey,
    NavigationTarget, accent_text, muted_text, subtle_text, ui_palette,
};
use crate::eframe_app::{
    BinaryDocument, ByteRange, FrameIndex,
    selection::{Selection, SelectionMode, SelectionPoint},
};

const MAX_VIRTUAL_SCROLL_ROWS: usize = 1_000_000;

/// 灰度位图降采样时，每个方向在块内最多取的样本数。
const GRAYSCALE_BLOCK_SAMPLES: usize = 2;

/// 采样窗口在视口四周额外覆盖的余量（占视口尺寸的比例），窗口内平移可直接复用纹理。
const GRAYSCALE_SAMPLE_MARGIN: f32 = 0.25;

/// 滚轮每点滚动量对应的缩放指数，一个滚轮刻度（约 40 点）约放大 20%。
const GRAYSCALE_ZOOM_SPEED: f32 = 0.005;

/// 交互结束后等待多久再按当前倍率细化纹理（用于安排一次重绘）。
const GRAYSCALE_REFINE_DELAY: Duration = Duration::from_millis(50);

/// 鹰眼图（全图缩略图）的最大尺寸。
const GRAYSCALE_OVERVIEW_MAX_WIDTH: f32 = 168.0;
const GRAYSCALE_OVERVIEW_MAX_HEIGHT: f32 = 126.0;
/// 鹰眼图单边的最小长度，避免极端长宽比时缩成一条线而无法点击。
const GRAYSCALE_OVERVIEW_MIN_SIDE: f32 = 12.0;

/// 鹰眼图与面板边缘的间距。
const GRAYSCALE_OVERVIEW_MARGIN: f32 = 8.0;

impl BesApp {
    #[doc = "按当前显示模式绘制可滚动的二进制数据视图。"]
    pub(super) fn hex_view(&mut self, ui: &mut egui::Ui) {
        let Some(document) = self.document.as_ref() else {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label(
                        RichText::new("📂")
                            .size(48.0)
                            .color(accent_text(ui)),
                    );
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new("打开或拖拽文件开始分析")
                            .size(18.0)
                            .color(muted_text(ui)),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("支持任意二进制文件格式")
                            .size(13.0)
                            .color(subtle_text(ui)),
                    );
                });
            });
            return;
        };
        if document.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("空文件")
                        .size(16.0)
                        .color(subtle_text(ui)),
                );
            });
            return;
        }
        if self.display_mode == DisplayMode::Bitmap {
            self.bitmap_view(ui);
            return;
        }
        if self.display_mode == DisplayMode::GrayscaleBitmap {
            self.grayscale_bitmap_view(ui);
            return;
        }
        if self.display_mode == DisplayMode::VariableFrame {
            self.variable_frame_view(ui);
            return;
        }

        let bytes_per_row = self.bytes_per_row.max(1);
        let row_count_u64 = document.len().div_ceil(bytes_per_row as u64);
        let row_count = usize::try_from(row_count_u64).unwrap_or(usize::MAX);
        let scroll_row_count = virtual_scroll_row_count(row_count);
        let row_height = ui.text_style_height(&TextStyle::Monospace) + 5.0;
        let matching = &self.search_results;
        let display_mode = self.display_mode;
        let vertical_axis_mode = self.vertical_axis_mode;
        let navigation = self.pending_navigation.take();
        let content_width = Self::AXIS_WIDTH
            + match display_mode {
                DisplayMode::Bitmap => unreachable!(),
                DisplayMode::GrayscaleBitmap => unreachable!(),
                DisplayMode::FixedBitText => bytes_per_row as f32 * Self::BIT_TEXT_CELL_WIDTH,
                DisplayMode::FixedHex => bytes_per_row as f32 * Self::BYTE_CELL_WIDTH,
                DisplayMode::Character => bytes_per_row as f32 * ASCII_CELL_WIDTH,
                DisplayMode::HexCharacterMapping => {
                    bytes_per_row as f32 * (Self::BYTE_CELL_WIDTH + ASCII_CELL_WIDTH)
                }
                DisplayMode::VariableFrame => unreachable!(),
            };
        let mut scroll = ScrollArea::both().auto_shrink([false, false]);
        scroll = match navigation {
            Some(NavigationTarget::FirstRow) => scroll.vertical_scroll_offset(0.0),
            Some(NavigationTarget::LastRow) => scroll.vertical_scroll_offset(
                last_row_scroll_offset(scroll_row_count, row_height, ui.spacing().item_spacing.y),
            ),
            Some(NavigationTarget::FirstColumn) => scroll.horizontal_scroll_offset(0.0),
            Some(NavigationTarget::LastColumn) => scroll.horizontal_scroll_offset(content_width),
            None => scroll,
        };
        scroll.show_rows(ui, row_height, scroll_row_count, |ui, rows| {
            let rows = visible_document_rows(rows, scroll_row_count, row_count);
            for row in rows {
                let start = row as u64 * bytes_per_row as u64;
                let len = (document.len() - start).min(bytes_per_row as u64);
                let Ok(bytes) = document.read(ByteRange::new(start, len)) else {
                    ui.colored_label(Color32::RED, "读取失败");
                    continue;
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let (axis_placeholder, _) = ui.allocate_exact_size(
                        Vec2::new(Self::AXIS_WIDTH, row_height),
                        Sense::hover(),
                    );
                    match display_mode {
                        DisplayMode::Bitmap => unreachable!(),
                        DisplayMode::GrayscaleBitmap => unreachable!(),
                        DisplayMode::VariableFrame => unreachable!(),
                        DisplayMode::FixedBitText => paint_text_cells(
                            ui,
                            &bytes,
                            start,
                            bytes_per_row,
                            row_height,
                            Self::BIT_TEXT_CELL_WIDTH,
                            &mut self.cursor,
                            matching,
                            self.selection_mode,
                            &mut self.selection,
                            document.len(),
                            format_bit_text,
                        ),
                        DisplayMode::FixedHex => paint_text_cells(
                            ui,
                            &bytes,
                            start,
                            bytes_per_row,
                            row_height,
                            Self::BYTE_CELL_WIDTH,
                            &mut self.cursor,
                            matching,
                            self.selection_mode,
                            &mut self.selection,
                            document.len(),
                            |byte| format!("{byte:02X}"),
                        ),
                        DisplayMode::Character => paint_character_cells(
                            ui,
                            &bytes,
                            start,
                            bytes_per_row,
                            row_height,
                            &mut self.cursor,
                            matching,
                            self.selection_mode,
                            &mut self.selection,
                            document.len(),
                        ),
                        DisplayMode::HexCharacterMapping => {
                            paint_text_cells(
                                ui,
                                &bytes,
                                start,
                                bytes_per_row,
                                row_height,
                                Self::BYTE_CELL_WIDTH,
                                &mut self.cursor,
                                matching,
                                self.selection_mode,
                                &mut self.selection,
                                document.len(),
                                |byte| format!("{byte:02X}"),
                            );
                            paint_character_cells(
                                ui,
                                &bytes,
                                start,
                                bytes_per_row,
                                row_height,
                                &mut self.cursor,
                                matching,
                                self.selection_mode,
                                &mut self.selection,
                                document.len(),
                            );
                        }
                    }
                    let axis_rect = fixed_axis_rect(ui.clip_rect(), axis_placeholder);
                    ui.painter()
                        .rect_filled(axis_rect, 0.0, ui.visuals().panel_fill);
                    paint_axis_divider(ui, axis_rect);
                    ui.painter().text(
                        axis_rect.right_center() - Vec2::new(4.0, 0.0),
                        Align2::RIGHT_CENTER,
                        vertical_axis_mode.value(row, start, len),
                        FontId::monospace(ui.text_style_height(&TextStyle::Monospace)),
                        ui.visuals().text_color(),
                    );
                });
            }
        });
    }

    #[doc = "按帧下标绘制不定帧长视图，每行按需读取并显示一个完整帧。"]
    pub(super) fn variable_frame_view(&mut self, ui: &mut egui::Ui) {
        if self.frames.is_empty() {
            let message = if self.frame_task.is_some() {
                "正在切分帧…"
            } else {
                "请在工具栏“帧”分组填写同步码，然后点击“切分”"
            };
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(message)
                        .size(15.0)
                        .color(subtle_text(ui)),
                );
            });
            return;
        }
        let Some(document) = self.document.as_ref() else {
            return;
        };
        let frame_count = self.frames.len();
        let max_frame_columns = usize::try_from(self.frame_longest_len).unwrap_or(usize::MAX);
        let row_height = ui.text_style_height(&TextStyle::Monospace) + 5.0;
        let matching = &self.search_results;
        let vertical_axis_mode = self.vertical_axis_mode;
        let content_width = Self::AXIS_WIDTH + max_frame_columns as f32 * Self::BYTE_CELL_WIDTH;
        let navigation = self.pending_navigation.take();
        let frame_scroll = self.pending_frame_scroll.take();
        let mut scroll = ScrollArea::both().auto_shrink([false, false]);
        if let Some(index) = frame_scroll {
            scroll = scroll.vertical_scroll_offset(frame_scroll_offset(
                index.min(frame_count - 1),
                row_height,
                ui.spacing().item_spacing.y,
            ));
        }
        scroll = match navigation {
            Some(NavigationTarget::FirstColumn) => scroll.horizontal_scroll_offset(0.0),
            Some(NavigationTarget::LastColumn) => scroll.horizontal_scroll_offset(content_width),
            _ => scroll,
        };
        scroll.show_rows(ui, row_height, frame_count, |ui, rows| {
            for index in rows {
                let Some(frame) = self.frames.get(index).copied() else {
                    continue;
                };
                let frame_columns = frame_column_count(frame);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let (axis_placeholder, _) = ui.allocate_exact_size(
                        Vec2::new(Self::AXIS_WIDTH, row_height),
                        Sense::hover(),
                    );
                    if paint_frame_cells(
                        ui,
                        document,
                        frame,
                        frame_columns,
                        row_height,
                        &mut self.cursor,
                        matching,
                        document.len(),
                    )
                    .is_err()
                    {
                        ui.colored_label(Color32::RED, "读取失败");
                    }
                    let axis_rect = fixed_axis_rect(ui.clip_rect(), axis_placeholder);
                    ui.painter()
                        .rect_filled(axis_rect, 0.0, ui.visuals().panel_fill);
                    paint_axis_divider(ui, axis_rect);
                    ui.painter().text(
                        axis_rect.right_center() - Vec2::new(4.0, 0.0),
                        Align2::RIGHT_CENTER,
                        vertical_axis_mode.value(index, frame.start, frame.len),
                        FontId::monospace(ui.text_style_height(&TextStyle::Monospace)),
                        ui.visuals().text_color(),
                    );
                });
            }
        });
    }

    #[doc = "以位图形式绘制可见范围内的二进制数据。"]
    pub(super) fn bitmap_view(&mut self, ui: &mut egui::Ui) {
        let Some(document) = self.document.as_ref() else {
            return;
        };
        let bytes_per_row = self.bytes_per_row.max(1);
        let row_count_u64 = document.len().div_ceil(bytes_per_row as u64);
        let row_count = usize::try_from(row_count_u64).unwrap_or(usize::MAX);
        let scroll_row_count = virtual_scroll_row_count(row_count);
        let content_width = Self::AXIS_WIDTH + bytes_per_row as f32 * 8.0 * Self::BITMAP_PIXEL_SIZE;
        let matching = &self.search_results;
        let vertical_axis_mode = self.vertical_axis_mode;

        let navigation = self.pending_navigation.take();
        let mut scroll = ScrollArea::both().auto_shrink([false, false]);
        scroll = match navigation {
            Some(NavigationTarget::FirstRow) => scroll.vertical_scroll_offset(0.0),
            Some(NavigationTarget::LastRow) => {
                scroll.vertical_scroll_offset(last_row_scroll_offset(
                    scroll_row_count,
                    Self::BITMAP_PIXEL_SIZE,
                    ui.spacing().item_spacing.y,
                ))
            }
            Some(NavigationTarget::FirstColumn) => scroll.horizontal_scroll_offset(0.0),
            Some(NavigationTarget::LastColumn) => scroll.horizontal_scroll_offset(content_width),
            None => scroll,
        };
        scroll.show_rows(ui, Self::BITMAP_PIXEL_SIZE, scroll_row_count, |ui, rows| {
            let rows = visible_document_rows(rows, scroll_row_count, row_count);
            let (content_rect, response) = ui.allocate_exact_size(
                Vec2::new(content_width, rows.len() as f32 * Self::BITMAP_PIXEL_SIZE),
                Sense::click_and_drag(),
            );
            let bitmap_rect = Rect::from_min_max(
                egui::Pos2::new(content_rect.left() + Self::AXIS_WIDTH, content_rect.top()),
                content_rect.max,
            );
            let axis_step = (ui.text_style_height(&TextStyle::Monospace) / Self::BITMAP_PIXEL_SIZE)
                .ceil()
                .max(1.0) as usize;
            let visible_bits = visible_column_range(
                bitmap_rect,
                ui.clip_rect(),
                bytes_per_row * 8,
                Self::BITMAP_PIXEL_SIZE,
            );
            if visible_bits.is_empty() || rows.is_empty() {
                return;
            }

            let first_byte = visible_bits.start / 8;
            let last_byte = visible_bits.end.div_ceil(8).min(bytes_per_row);
            let read_start = rows.start as u64 * bytes_per_row as u64 + first_byte as u64;
            let read_end = ((rows.end - 1) as u64 * bytes_per_row as u64 + last_byte as u64)
                .min(document.len());
            let Ok(data) = document.read(ByteRange::new(
                read_start,
                read_end.saturating_sub(read_start),
            )) else {
                ui.colored_label(Color32::RED, "读取失败");
                return;
            };

            let image_width = visible_bits.len();
            let image_height = rows.len();
            let mut pixels = vec![Color32::WHITE; image_width * image_height];
            for (image_y, row) in rows.clone().enumerate() {
                for (image_x, bit_column) in visible_bits.clone().enumerate() {
                    let byte_column = bit_column / 8;
                    let offset = row as u64 * bytes_per_row as u64 + byte_column as u64;
                    if offset >= document.len() {
                        continue;
                    }
                    let byte = data[(offset - read_start) as usize];
                    let is_set = byte & (1 << (7 - bit_column % 8)) != 0;
                    let selected = self.cursor == Some(offset)
                        || self.selection.is_some_and(|selection| {
                            selection.contains(offset, bytes_per_row, document.len())
                        });
                    let is_match = matching.binary_search(&offset).is_ok();
                    pixels[image_y * image_width + image_x] =
                        bitmap_pixel_color(is_set, selected, is_match);
                }
            }

            let image = egui::ColorImage::new([image_width, image_height], pixels);
            if let Some(texture) = &mut self.bitmap_texture {
                texture.set(image, egui::TextureOptions::NEAREST);
            } else {
                self.bitmap_texture = Some(ui.ctx().load_texture(
                    "bes_bitmap_view",
                    image,
                    egui::TextureOptions::NEAREST,
                ));
            }
            let texture = self.bitmap_texture.as_ref().expect("texture was created");
            let image_rect = Rect::from_min_size(
                bitmap_rect.min
                    + Vec2::new(visible_bits.start as f32 * Self::BITMAP_PIXEL_SIZE, 0.0),
                Vec2::new(
                    image_width as f32 * Self::BITMAP_PIXEL_SIZE,
                    image_height as f32 * Self::BITMAP_PIXEL_SIZE,
                ),
            );
            ui.painter().image(
                texture.id(),
                image_rect,
                Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );

            let axis_rect = fixed_axis_rect(
                ui.clip_rect(),
                Rect::from_min_size(
                    content_rect.min,
                    Vec2::new(Self::AXIS_WIDTH, content_rect.height()),
                ),
            );
            ui.painter()
                .rect_filled(axis_rect, 0.0, ui.visuals().panel_fill);
            paint_axis_divider(ui, axis_rect);
            let first_axis_row = rows.start.div_ceil(axis_step) * axis_step;
            for axis_row in (first_axis_row..rows.end).step_by(axis_step) {
                let start = axis_row as u64 * bytes_per_row as u64;
                let len = (document.len() - start).min(bytes_per_row as u64);
                ui.painter().text(
                    egui::Pos2::new(
                        axis_rect.right() - 4.0,
                        axis_rect.top() + (axis_row - rows.start) as f32 * Self::BITMAP_PIXEL_SIZE,
                    ),
                    Align2::RIGHT_TOP,
                    vertical_axis_mode.value(axis_row, start, len),
                    FontId::monospace(12.0),
                    ui.visuals().text_color(),
                );
            }

            update_selection_from_response(
                ui,
                response,
                bitmap_rect,
                8.0 * Self::BITMAP_PIXEL_SIZE,
                Self::BITMAP_PIXEL_SIZE,
                rows.start as u64 * bytes_per_row as u64,
                &mut self.cursor,
                self.selection_mode,
                &mut self.selection,
                bytes_per_row,
                document.len(),
            );
        });
    }

    #[doc = "灰度位图视图：按 bpp 采样原始数据生成灰度图，支持缩放和平移。"]
    pub(super) fn grayscale_bitmap_view(&mut self, ui: &mut egui::Ui) {
        // 克隆 Arc 让文档借用与后续 &mut self 调用解耦，避免借用冲突
        let Some(document) = self.document.clone() else {
            return;
        };
        let total_bits = document.len() as u128 * 8;
        if total_bits == 0 {
            return;
        }

        let bpp = self.grayscale.bits_per_pixel.value() as usize;
        let pixels_per_row = self.grayscale.pixels_per_row.max(1);
        let total_pixels = (total_bits / bpp as u128) as u64;
        if total_pixels == 0 {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("文件太小，无法按当前参数生成图像")
                        .size(13.0)
                        .color(subtle_text(ui)),
                );
            });
            return;
        }

        let image_width = pixels_per_row as u64;
        let image_height = total_pixels.div_ceil(image_width);

        // 视口取整个面板：停靠区把标签内容放进滚动容器，available_rect 会停在上一帧的
        // 内容尺寸上，用它会让视图缩成一小块、图像被画到面板之外。
        let viewport_rect = ui.max_rect().intersect(ui.clip_rect());
        if viewport_rect.width() <= 1.0 || viewport_rect.height() <= 1.0 {
            return;
        }
        let response = ui.allocate_rect(viewport_rect, Sense::drag() | Sense::hover());
        // 鹰眼图占住右下角，落在它上面的滚轮/拖拽交给鹰眼图自己处理
        let overview_rect = grayscale_overview_rect(viewport_rect, image_width, image_height);
        let pointer_over_overview = overview_rect.is_some_and(|rect| {
            ui.input(|input| input.pointer.hover_pos()).is_some_and(|pos| rect.contains(pos))
        });

        // 缩放下限随图像尺寸变化：整幅图刚好放进视口时即为最小倍率
        let fit_zoom = grayscale_fit_zoom(viewport_rect.size(), image_width, image_height);
        let min_zoom = fit_zoom.min(0.5);
        let mut zoom = self.grayscale.zoom.clamp(min_zoom, 64.0);
        let mut pan_x = self.grayscale.pan_x;
        let mut pan_y = self.grayscale.pan_y;
        // 只有视图内的操作（滚轮/快捷键/全图）才回写缩放
        let mut zoom_changed_by_view = false;

        // 背景填充
        let bg_color = ui.visuals().code_bg_color;
        ui.painter()
            .with_clip_rect(viewport_rect)
            .rect_filled(viewport_rect, 0.0, bg_color);

        // ========== 滚轮缩放：以鼠标位置为锚点 ==========
        if response.hovered() && !pointer_over_overview {
            let wheel_delta = response.ctx.input(|i| i.smooth_scroll_delta.y);
            if wheel_delta.abs() > 0.0 {
                // 指数步进：滚轮上滚放大、下滚缩小，缩得越远每格变化越细，且小倍率下也能生效
                let factor = (wheel_delta * GRAYSCALE_ZOOM_SPEED)
                    .exp()
                    .clamp(0.5, 2.0);
                let old_zoom = zoom;
                let new_zoom = (zoom * factor).clamp(min_zoom, 64.0);
                if new_zoom != old_zoom {
                    zoom = new_zoom;
                    zoom_changed_by_view = true;
                    if let Some(mouse_pos) = response.hover_pos() {
                        let world_x =
                            (mouse_pos.x - viewport_rect.left() - pan_x * old_zoom) / old_zoom;
                        let world_y =
                            (mouse_pos.y - viewport_rect.top() - pan_y * old_zoom) / old_zoom;
                        pan_x = (mouse_pos.x - viewport_rect.left() - world_x * zoom) / zoom;
                        pan_y = (mouse_pos.y - viewport_rect.top() - world_y * zoom) / zoom;
                    }
                }
            }
        }

        // ========== 拖拽平移：左键/中键/右键 ==========
        if response.dragged() && !pointer_over_overview {
            let delta = response.drag_delta();
            pan_x += delta.x / zoom;
            pan_y += delta.y / zoom;
        }

        // ========== 快捷键 ==========
        if response.hovered() && ui.input(|input| input.key_pressed(egui::Key::R)) {
            pan_x = 0.0;
            pan_y = 0.0;
        }
        if response.hovered() && ui.input(|input| input.key_pressed(egui::Key::F)) {
            zoom = fit_zoom;
            zoom_changed_by_view = true;
            pan_x = 0.0;
            pan_y = 0.0;
        }
        // 工具栏“全图”按钮的请求与本帧快捷键等价
        if std::mem::take(&mut self.grayscale.fit_requested) {
            zoom = fit_zoom;
            zoom_changed_by_view = true;
            pan_x = 0.0;
            pan_y = 0.0;
        }

        // 平移边界：图像比视口小时居中显示，否则让图像始终铺满视口
        pan_x = clamp_grayscale_pan(pan_x, image_width as f32, viewport_rect.width() / zoom);
        pan_y = clamp_grayscale_pan(pan_y, image_height as f32, viewport_rect.height() / zoom);

        // 写回状态。缩放在输入框编辑期间不能回写：egui 的 DragValue 一旦发现值被外部改动，
        // 就会丢弃用户正在输入的文本，出现 “0.1.046” 这类拼接。
        if zoom_changed_by_view {
            self.grayscale.zoom = zoom;
        }
        self.grayscale.min_zoom = min_zoom;
        self.grayscale.pan_x = pan_x;
        self.grayscale.pan_y = pan_y;

        // ========== 采样窗口与纹理复用 ==========
        // 视口对应的图像坐标范围（pan 以图像像素为单位，乘 zoom 得到屏幕偏移）
        let view_left = -pan_x;
        let view_top = -pan_y;
        let view_width_px = viewport_rect.width() / zoom;
        let view_height_px = viewport_rect.height() / zoom;
        let Some((win_col, win_row, win_w, win_h)) = grayscale_sample_window(
            image_width as usize,
            image_height as usize,
            view_left,
            view_top,
            view_width_px,
            view_height_px,
        ) else {
            self.draw_grayscale_info_overlay(ui, viewport_rect, image_width, image_height, 0.0);
            return;
        };

        // 缩小时每个纹理像素覆盖 stride×stride 个原图像素，纹理尺寸因此与视口同量级，
        // 避免“全图”视图下采样量按图像像素总数爆炸。
        let required_stride = grayscale_sample_stride(zoom);

        // ========== 帧间缓存判断：参数一致且旧窗口仍覆盖视口时，平移不再重采样 ==========
        let bpp_value = self.grayscale.bits_per_pixel.value();
        let max_val = (self.grayscale.bits_per_pixel.levels() - 1).max(1);
        let cached_matches_view = self.grayscale_texture.is_some()
            && self.grayscale_cache.is_some_and(|key| {
                key.bits_per_pixel == bpp_value
                    && key.pixels_per_row == pixels_per_row
                    && key.start_col as f32 <= view_left
                    && (key.start_col + key.vis_w) as f32 >= view_left + view_width_px
                    && key.start_row as f32 <= view_top
                    && (key.start_row + key.vis_h) as f32 >= view_top + view_height_px
            });
        let cached_stride_ok = self
            .grayscale_cache
            .is_some_and(|key| key.stride <= required_stride);
        // 交互过程中（滚轮/拖拽）优先保证画面完整：分辨率不足时先用 GPU 放大旧纹理顶着显示，
        // 停下后再按当前倍率重采样一次，避免连续缩放时每帧都阻塞在重采样上。
        let interacting = response.dragged() || ui.input(|input| input.is_scrolling());
        if cached_matches_view && !cached_stride_ok && interacting {
            ui.ctx().request_repaint_after(GRAYSCALE_REFINE_DELAY);
        }
        let need_resample = !cached_matches_view || (!cached_stride_ok && !interacting);

        if need_resample {
            // 采样并生成灰度图
            let pixels = sample_grayscale_pixels(
                &document,
                bpp,
                image_width,
                max_val,
                win_col,
                win_row,
                win_w,
                win_h,
                required_stride,
            );
            let image = egui::ColorImage::new(
                [
                    win_w.div_ceil(required_stride),
                    win_h.div_ceil(required_stride),
                ],
                pixels,
            );
            if let Some(texture) = &mut self.grayscale_texture {
                texture.set(image, egui::TextureOptions::NEAREST);
            } else {
                self.grayscale_texture = Some(ui.ctx().load_texture(
                    "bes_grayscale_bitmap",
                    image,
                    egui::TextureOptions::NEAREST,
                ));
            }
            self.grayscale_cache = Some(GrayscaleCacheKey {
                bits_per_pixel: bpp_value,
                pixels_per_row,
                start_col: win_col,
                start_row: win_row,
                vis_w: win_w,
                vis_h: win_h,
                stride: required_stride,
            });
        }

        // ========== 渲染（GPU 缩放） ==========
        // 按纹理实际覆盖的窗口摆放：放大后即使本帧还没重采样，旧纹理也显示在正确位置
        let Some(cache_key) = self.grayscale_cache else {
            self.draw_grayscale_info_overlay(ui, viewport_rect, image_width, image_height, 0.0);
            return;
        };
        let Some(texture) = self.grayscale_texture.as_ref() else {
            self.draw_grayscale_info_overlay(ui, viewport_rect, image_width, image_height, 0.0);
            return;
        };
        let draw_rect = Rect::from_min_size(
            egui::pos2(
                viewport_rect.left() + cache_key.start_col as f32 * zoom + pan_x * zoom,
                viewport_rect.top() + cache_key.start_row as f32 * zoom + pan_y * zoom,
            ),
            Vec2::new(
                cache_key.vis_w as f32 * zoom,
                cache_key.vis_h as f32 * zoom,
            ),
        );

        ui.painter().with_clip_rect(viewport_rect).image(
            texture.id(),
            draw_rect,
            Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );

        // 绘制状态覆盖层与鹰眼图
        let overview_inset =
            overview_rect.map_or(0.0, |rect| rect.height() + GRAYSCALE_OVERVIEW_MARGIN);
        self.draw_grayscale_info_overlay(
            ui,
            viewport_rect,
            image_width,
            image_height,
            overview_inset,
        );
        if let Some(rect) = overview_rect {
            self.draw_grayscale_overview(
                ui,
                rect,
                &document,
                image_width,
                image_height,
                bpp,
                max_val,
                viewport_rect,
            );
        }
    }

    #[doc = "绘制右下角鹰眼图：全图缩略图 + 当前视口框，点击或拖拽可快速定位。"]
    #[allow(clippy::too_many_arguments)]
    fn draw_grayscale_overview(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        document: &BinaryDocument,
        image_width: u64,
        image_height: u64,
        bpp: usize,
        max_val: u32,
        viewport: Rect,
    ) {
        let key = GrayscaleOverviewKey {
            bits_per_pixel: self.grayscale.bits_per_pixel.value(),
            pixels_per_row: self.grayscale.pixels_per_row.max(1),
            image_width,
            image_height,
        };
        let stride = grayscale_overview_stride(image_width, image_height);
        if self.grayscale_overview_cache != Some(key)
            || self.grayscale_overview_texture.is_none()
        {
            let pixels = sample_grayscale_pixels(
                document,
                bpp,
                image_width,
                max_val,
                0,
                0,
                image_width as usize,
                image_height as usize,
                stride,
            );
            let image = egui::ColorImage::new(
                [
                    (image_width as usize).div_ceil(stride),
                    (image_height as usize).div_ceil(stride),
                ],
                pixels,
            );
            if let Some(texture) = &mut self.grayscale_overview_texture {
                texture.set(image, egui::TextureOptions::NEAREST);
            } else {
                self.grayscale_overview_texture = Some(ui.ctx().load_texture(
                    "bes_grayscale_overview",
                    image,
                    egui::TextureOptions::NEAREST,
                ));
            }
            self.grayscale_overview_cache = Some(key);
        }
        let Some(texture) = self.grayscale_overview_texture.as_ref() else {
            return;
        };

        let zoom = self.grayscale.zoom;
        let view_w = viewport.width() / zoom;
        let view_h = viewport.height() / zoom;
        let response = ui.interact(
            rect,
            ui.id().with("grayscale_overview"),
            Sense::click_and_drag(),
        );
        if (response.clicked() || response.dragged())
            && let Some(pos) = response.interact_pointer_pos()
        {
            let nx = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            let ny = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
            let left = nx * image_width as f32 - view_w / 2.0;
            let top = ny * image_height as f32 - view_h / 2.0;
            self.grayscale.pan_x = clamp_grayscale_pan(-left, image_width as f32, view_w);
            self.grayscale.pan_y = clamp_grayscale_pan(-top, image_height as f32, view_h);
        }

        let painter = ui.painter().with_clip_rect(viewport);
        painter.rect_filled(rect.expand(1.0), 2.0, Color32::from_black_alpha(160));
        painter.image(
            texture.id(),
            rect,
            Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        painter.rect_stroke(rect, 0.0, ui.visuals().window_stroke, egui::StrokeKind::Inside);

        // 当前视口在图中的位置
        let view_left = -self.grayscale.pan_x;
        let view_top = -self.grayscale.pan_y;
        let to_mini = |x: f32, y: f32| {
            egui::pos2(
                rect.left() + (x / image_width as f32) * rect.width(),
                rect.top() + (y / image_height as f32) * rect.height(),
            )
        };
        let view_rect = Rect::from_min_max(
            to_mini(view_left, view_top),
            to_mini(view_left + view_w, view_top + view_h),
        )
        .intersect(rect);
        if view_rect.is_positive() {
            // 视口框用高饱和暖色，并先叠一圈深色描边打底，灰度图明暗区域都能看清
            painter.rect_filled(view_rect, 0.0, Color32::from_white_alpha(24));
            painter.rect_stroke(
                view_rect,
                0.0,
                egui::Stroke::new(3.5, Color32::from_black_alpha(170)),
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                view_rect,
                0.0,
                egui::Stroke::new(1.5, Color32::from_rgb(255, 170, 32)),
                egui::StrokeKind::Inside,
            );
        }
    }

    #[doc = "绘制灰度位图的状态信息覆盖层。"]
    fn draw_grayscale_info_overlay(
        &self,
        ui: &mut egui::Ui,
        viewport: Rect,
        image_width: u64,
        image_height: u64,
        bottom_inset: f32,
    ) {
        let info = format!(
            "{} × {} px  |  {:.1}×  |  滚轮缩放  |  拖拽平移  |  R 重置  |  F 适配视口",
            image_width, image_height, self.grayscale.zoom
        );
        let font_id = FontId::monospace(11.0);
        let fallback = ui.visuals().text_color();
        // 用 PLACEHOLDER 排版，再由 galley 的 fallback_color 着色；TRANSPARENT 会被原样保留导致文字不可见
        let galley = ui.painter().layout_no_wrap(info, font_id, Color32::PLACEHOLDER);
        let padding = egui::Margin::symmetric(8, 4);
        let info_size = galley.size() + Vec2::new(
            padding.left as f32 + padding.right as f32,
            padding.top as f32 + padding.bottom as f32,
        );
        let info_rect = Rect::from_min_size(
            viewport.right_bottom()
                - Vec2::new(info_size.x + 8.0, info_size.y + 8.0 + bottom_inset),
            info_size,
        );
        ui.painter()
            .rect_filled(info_rect, 4.0, Color32::from_rgba_unmultiplied(0, 0, 0, 180));
        ui.painter().galley(
            info_rect.min + Vec2::new(padding.left as f32, padding.top as f32),
            galley,
            fallback,
        );
    }
}

pub(super) fn fixed_axis_rect(viewport: Rect, scrolled_axis_rect: Rect) -> Rect {
    Rect::from_min_size(
        egui::Pos2::new(viewport.left(), scrolled_axis_rect.top()),
        scrolled_axis_rect.size(),
    )
}

pub(super) fn last_row_scroll_offset(row_count: usize, row_height: f32, row_spacing: f32) -> f32 {
    ((row_height + row_spacing) * row_count as f32 - row_spacing).max(0.0)
}

pub(super) fn virtual_scroll_row_count(document_row_count: usize) -> usize {
    document_row_count.min(MAX_VIRTUAL_SCROLL_ROWS)
}

pub(super) fn visible_document_rows(
    visible_scroll_rows: Range<usize>,
    scroll_row_count: usize,
    document_row_count: usize,
) -> Range<usize> {
    let visible_count = visible_scroll_rows.len().min(document_row_count);
    let max_document_start = document_row_count.saturating_sub(visible_count);
    let max_scroll_start = scroll_row_count.saturating_sub(visible_count);
    let start = if max_scroll_start == 0 {
        0
    } else {
        (visible_scroll_rows.start as u128 * max_document_start as u128 / max_scroll_start as u128)
            as usize
    };
    start..start + visible_count
}

fn paint_axis_divider(ui: &egui::Ui, axis_rect: Rect) {
    let x = axis_rect.right() - 0.5;
    ui.painter().line_segment(
        [
            egui::pos2(x, axis_rect.top()),
            egui::pos2(x, axis_rect.bottom()),
        ],
        ui.visuals().window_stroke,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_text_cells(
    ui: &mut egui::Ui,
    bytes: &[u8],
    start: u64,
    total_columns: usize,
    row_height: f32,
    cell_width: f32,
    cursor: &mut Option<u64>,
    matching: &[u64],
    selection_mode: SelectionMode,
    selection: &mut Option<Selection>,
    document_len: u64,
    format_byte: impl Fn(u8) -> String,
) {
    let (content_rect, response) = ui.allocate_exact_size(
        Vec2::new(total_columns as f32 * cell_width, row_height),
        Sense::click_and_drag(),
    );
    for column in visible_column_range(content_rect, ui.clip_rect(), bytes.len(), cell_width) {
        let offset = start + column as u64;
        let cell_rect = Rect::from_min_size(
            content_rect.min + Vec2::new(column as f32 * cell_width, 0.0),
            Vec2::new(cell_width, row_height),
        );
        let selection_highlighted = selection
            .is_some_and(|selection| selection.contains(offset, total_columns, document_len));
        paint_cell_background(
            ui,
            cell_rect,
            *cursor == Some(offset),
            selection_highlighted,
            matching,
            offset,
        );
        ui.painter().text(
            cell_rect.center(),
            Align2::CENTER_CENTER,
            format_byte(bytes[column]),
            FontId::monospace(14.0),
            if selection_highlighted || *cursor == Some(offset) {
                ui.visuals().selection.stroke.color
            } else {
                ui.visuals().text_color()
            },
        );
    }
    update_selection_from_response(
        ui,
        response,
        content_rect,
        cell_width,
        row_height,
        start,
        cursor,
        selection_mode,
        selection,
        total_columns,
        document_len,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_character_cells(
    ui: &mut egui::Ui,
    bytes: &[u8],
    start: u64,
    total_columns: usize,
    row_height: f32,
    cursor: &mut Option<u64>,
    matching: &[u64],
    selection_mode: SelectionMode,
    selection: &mut Option<Selection>,
    document_len: u64,
) {
    let (content_rect, response) = ui.allocate_exact_size(
        Vec2::new(total_columns as f32 * ASCII_CELL_WIDTH, row_height),
        Sense::click_and_drag(),
    );
    let visible = visible_column_range(content_rect, ui.clip_rect(), bytes.len(), ASCII_CELL_WIDTH);
    let mut text = String::with_capacity(visible.len());
    for column in visible.clone() {
        let offset = start + column as u64;
        let cell_rect = Rect::from_min_size(
            content_rect.min + Vec2::new(column as f32 * ASCII_CELL_WIDTH, 0.0),
            Vec2::new(ASCII_CELL_WIDTH, row_height),
        );
        paint_cell_background(
            ui,
            cell_rect,
            *cursor == Some(offset),
            selection
                .is_some_and(|selection| selection.contains(offset, total_columns, document_len)),
            matching,
            offset,
        );
        text.push(display_character(bytes[column]));
    }
    if !text.is_empty() {
        ui.painter().text(
            content_rect.min + Vec2::new(visible.start as f32 * ASCII_CELL_WIDTH, row_height / 2.0),
            Align2::LEFT_CENTER,
            text,
            FontId::monospace(14.0),
            ui.visuals().text_color(),
        );
    }
    update_selection_from_response(
        ui,
        response,
        content_rect,
        ASCII_CELL_WIDTH,
        row_height,
        start,
        cursor,
        selection_mode,
        selection,
        total_columns,
        document_len,
    );
}

fn bitmap_pixel_color(is_set: bool, selected: bool, is_match: bool) -> Color32 {
    match (selected, is_match, is_set) {
        (true, _, true) => Color32::from_rgb(70, 25, 150),
        (true, _, false) => Color32::from_rgb(205, 180, 255),
        (false, true, true) => Color32::from_rgb(130, 90, 0),
        (false, true, false) => Color32::from_rgb(255, 225, 120),
        (false, false, true) => Color32::BLACK,
        (false, false, false) => Color32::WHITE,
    }
}

pub(super) fn selection_background_color() -> Color32 {
    Color32::from_rgba_unmultiplied(70, 145, 220, 105)
}

fn paint_cell_background(
    ui: &egui::Ui,
    rect: Rect,
    cursor: bool,
    selected: bool,
    matching: &[u64],
    offset: u64,
) {
    let color = if selected {
        Some(selection_background_color())
    } else if cursor {
        Some(ui.visuals().selection.bg_fill)
    } else if matching.binary_search(&offset).is_ok() {
        Some(ui_palette(ui).match_fill)
    } else {
        None
    };
    if let Some(color) = color {
        ui.painter().rect_filled(rect, 2.0, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn update_selection_from_response(
    ui: &egui::Ui,
    response: egui::Response,
    content_rect: Rect,
    cell_width: f32,
    row_height: f32,
    start: u64,
    cursor: &mut Option<u64>,
    mode: SelectionMode,
    selection: &mut Option<Selection>,
    bytes_per_row: usize,
    document_len: u64,
) {
    if response.dragged()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let scroll_delta = edge_auto_scroll_delta(pointer, ui.clip_rect(), 32.0, 24.0);
        if scroll_delta != Vec2::ZERO {
            ui.scroll_with_delta(scroll_delta);
            ui.ctx().request_repaint();
        }
    }
    if !(response.clicked() || response.drag_started() || response.dragged()) {
        return;
    }
    let Some(pointer) = response.interact_pointer_pos() else {
        return;
    };
    let anchor_row = (start / bytes_per_row as u64) as isize;
    let row_delta = ((pointer.y - content_rect.top()) / row_height).floor() as isize;
    let row_count = document_len.div_ceil(bytes_per_row as u64) as isize;
    let row = (anchor_row + row_delta).clamp(0, row_count.saturating_sub(1)) as usize;
    let raw_column = ((pointer.x - content_rect.left()) / cell_width).floor() as isize;
    let column = raw_column.clamp(0, bytes_per_row.saturating_sub(1) as isize) as usize;
    let offset =
        (row as u64 * bytes_per_row as u64 + column as u64).min(document_len.saturating_sub(1));
    let point = SelectionPoint {
        row: (offset / bytes_per_row as u64) as usize,
        column: (offset % bytes_per_row as u64) as usize,
        offset,
    };
    *cursor = Some(offset);
    if response.clicked() || response.drag_started() {
        *selection = Some(Selection {
            mode,
            anchor: point,
            focus: point,
        });
    } else if let Some(selection) = selection
        .as_mut()
        .filter(|selection| selection.mode == mode)
    {
        selection.focus = point;
    }
}

pub(super) fn edge_auto_scroll_delta(
    pointer: egui::Pos2,
    viewport: Rect,
    edge_size: f32,
    max_speed: f32,
) -> Vec2 {
    fn axis_delta(position: f32, min: f32, max: f32, edge_size: f32, max_speed: f32) -> f32 {
        if position < min + edge_size {
            ((min + edge_size - position) / edge_size).clamp(0.0, 1.0) * max_speed
        } else if position > max - edge_size {
            -((position - (max - edge_size)) / edge_size).clamp(0.0, 1.0) * max_speed
        } else {
            0.0
        }
    }

    Vec2::new(
        axis_delta(
            pointer.x,
            viewport.left(),
            viewport.right(),
            edge_size,
            max_speed,
        ),
        axis_delta(
            pointer.y,
            viewport.top(),
            viewport.bottom(),
            edge_size,
            max_speed,
        ),
    )
}

pub(super) fn display_character(byte: u8) -> char {
    if byte.is_ascii_graphic() || byte == b' ' || byte >= 0xA0 {
        char::from(byte)
    } else {
        '·'
    }
}

pub(super) fn format_bit_text(byte: u8) -> String {
    format!("{byte:08b}")
}

fn visible_column_range(
    content: Rect,
    clip: Rect,
    column_count: usize,
    column_width: f32,
) -> std::ops::Range<usize> {
    let first = ((clip.left() - content.left()).max(0.0) / column_width).floor() as usize;
    let last = ((clip.right() - content.left()).max(0.0) / column_width).ceil() as usize;
    first.min(column_count)..last.min(column_count)
}

#[allow(clippy::too_many_arguments)]
fn paint_frame_cells(
    ui: &mut egui::Ui,
    document: &BinaryDocument,
    frame: FrameIndex,
    total_columns: usize,
    row_height: f32,
    cursor: &mut Option<u64>,
    matching: &[u64],
    document_len: u64,
) -> Result<(), crate::eframe_app::DocumentError> {
    let (content_rect, response) = ui.allocate_exact_size(
        Vec2::new(total_columns as f32 * BesApp::BYTE_CELL_WIDTH, row_height),
        Sense::click_and_drag(),
    );
    let hex_rect = Rect::from_min_size(
        content_rect.min,
        Vec2::new(total_columns as f32 * BesApp::BYTE_CELL_WIDTH, row_height),
    );
    let hex_columns = visible_column_range(
        hex_rect,
        ui.clip_rect(),
        total_columns,
        BesApp::BYTE_CELL_WIDTH,
    );
    let hex_bytes = document.read(ByteRange::new(
        frame.start + hex_columns.start as u64,
        hex_columns.len() as u64,
    ))?;
    for (column, byte) in hex_columns.zip(hex_bytes) {
        let offset = frame.start + column as u64;
        let cell_rect = Rect::from_min_size(
            hex_rect.min + Vec2::new(column as f32 * BesApp::BYTE_CELL_WIDTH, 0.0),
            Vec2::new(BesApp::BYTE_CELL_WIDTH, row_height),
        );
        paint_cell_background(
            ui,
            cell_rect,
            *cursor == Some(offset),
            false,
            matching,
            offset,
        );
        ui.painter().text(
            cell_rect.center(),
            Align2::CENTER_CENTER,
            format!("{byte:02X}"),
            FontId::monospace(14.0),
            if *cursor == Some(offset) {
                ui.visuals().selection.stroke.color
            } else {
                ui.visuals().text_color()
            },
        );
    }

    ui.painter().line_segment(
        [content_rect.left_bottom(), content_rect.right_bottom()],
        ui.visuals().window_stroke,
    );

    if (response.clicked() || response.dragged())
        && let Some(pointer) = response.interact_pointer_pos()
        && let Some(offset) =
            frame_click_offset(pointer.x, hex_rect, frame, total_columns, document_len)
    {
        *cursor = Some(offset);
    }
    Ok(())
}

fn frame_column_count(frame: FrameIndex) -> usize {
    usize::try_from(frame.len).unwrap_or(usize::MAX)
}

#[doc = "把帧视图中的鼠标横坐标换算为帧内字节偏移，落在帧尾之后返回 `None`。"]
pub(super) fn frame_click_offset(
    pointer_x: f32,
    hex_rect: Rect,
    frame: FrameIndex,
    bytes_per_row: usize,
    document_len: u64,
) -> Option<u64> {
    if !(hex_rect.left()..hex_rect.right()).contains(&pointer_x) {
        return None;
    }
    let column = ((pointer_x - hex_rect.left()) / BesApp::BYTE_CELL_WIDTH).floor() as usize;
    let visible = usize::try_from(frame.len)
        .unwrap_or(usize::MAX)
        .min(bytes_per_row);
    if column >= visible {
        return None;
    }
    let offset = frame.start + column as u64;
    (offset < document_len).then_some(offset)
}

#[doc = "返回把指定帧滚动到视口顶部所需的垂直滚动偏移。"]
pub(super) fn frame_scroll_offset(index: usize, row_height: f32, row_spacing: f32) -> f32 {
    index as f32 * (row_height + row_spacing)
}

#[doc = "计算把整幅图像放进视口所需的缩放倍率，不设 0.5 下限。"]
pub(super) fn grayscale_fit_zoom(viewport: Vec2, image_width: u64, image_height: u64) -> f32 {
    if viewport.x <= 0.0 || viewport.y <= 0.0 || image_width == 0 || image_height == 0 {
        return 1.0;
    }
    (viewport.x / image_width as f32)
        .min(viewport.y / image_height as f32)
        .clamp(0.0001, 64.0)
}

#[doc = "返回缩小视图下每个纹理像素覆盖的原图像素步长，使纹理尺寸不超过视口。"]
pub(super) fn grayscale_sample_stride(zoom: f32) -> usize {
    (1.0 / zoom.max(0.0001)).ceil().max(1.0) as usize
}

#[doc = "计算采样窗口（视口四周留出余量并裁剪到图像内），返回 (列起点, 行起点, 列数, 行数)。"]
pub(super) fn grayscale_sample_window(
    image_width: usize,
    image_height: usize,
    view_left: f32,
    view_top: f32,
    view_width_px: f32,
    view_height_px: f32,
) -> Option<(usize, usize, usize, usize)> {
    let margin_x = view_width_px.max(0.0) * GRAYSCALE_SAMPLE_MARGIN;
    let margin_y = view_height_px.max(0.0) * GRAYSCALE_SAMPLE_MARGIN;
    let col_start = (view_left - margin_x).floor().max(0.0) as usize;
    let row_start = (view_top - margin_y).floor().max(0.0) as usize;
    let col_end = ((view_left + view_width_px + margin_x).ceil().max(0.0) as usize).min(image_width);
    let row_end =
        ((view_top + view_height_px + margin_y).ceil().max(0.0) as usize).min(image_height);
    if col_end <= col_start || row_end <= row_start {
        return None;
    }
    Some((col_start, row_start, col_end - col_start, row_end - row_start))
}

#[doc = "鹰眼图相对原图的比例，等比缩放到最大尺寸以内。"]
fn grayscale_overview_scale(image_width: u64, image_height: u64) -> f32 {
    (GRAYSCALE_OVERVIEW_MAX_WIDTH / image_width.max(1) as f32)
        .min(GRAYSCALE_OVERVIEW_MAX_HEIGHT / image_height.max(1) as f32)
        .min(1.0)
}

#[doc = "鹰眼图纹理每个像素覆盖的原图像素数，保证纹理宽高都不超过鹰眼图最大尺寸。"]
pub(super) fn grayscale_overview_stride(image_width: u64, image_height: u64) -> usize {
    let stride_x = image_width.div_ceil(GRAYSCALE_OVERVIEW_MAX_WIDTH as u64);
    let stride_y = image_height.div_ceil(GRAYSCALE_OVERVIEW_MAX_HEIGHT as u64);
    stride_x.max(stride_y).max(1) as usize
}

#[doc = "计算鹰眼图在视口右下角的矩形；视口放不下时返回 None。"]
pub(super) fn grayscale_overview_rect(
    viewport: Rect,
    image_width: u64,
    image_height: u64,
) -> Option<Rect> {
    let scale = grayscale_overview_scale(image_width, image_height);
    let size = Vec2::new(
        (image_width as f32 * scale).max(GRAYSCALE_OVERVIEW_MIN_SIDE),
        (image_height as f32 * scale).max(GRAYSCALE_OVERVIEW_MIN_SIDE),
    );
    if viewport.width() < size.x + 2.0 * GRAYSCALE_OVERVIEW_MARGIN
        || viewport.height() < size.y + 2.0 * GRAYSCALE_OVERVIEW_MARGIN
    {
        return None;
    }
    Some(Rect::from_min_size(
        viewport.right_bottom()
            - Vec2::new(
                size.x + GRAYSCALE_OVERVIEW_MARGIN,
                size.y + GRAYSCALE_OVERVIEW_MARGIN,
            ),
        size,
    ))
}

#[doc = "限制平移量：图像比视口小时居中显示，否则让图像始终铺满视口。"]
pub(super) fn clamp_grayscale_pan(pan: f32, image_size: f32, view_size: f32) -> f32 {
    if image_size <= view_size {
        (view_size - image_size) / 2.0
    } else {
        pan.clamp(view_size - image_size, 0.0)
    }
}

#[doc = "返回图像坐标 (row, col) 处像素起始的 bit 偏移。"]
fn grayscale_pixel_bit(row: usize, col: usize, image_width: u64, bpp: usize) -> u128 {
    (row as u128 * image_width as u128 + col as u128) * bpp as u128
}

#[doc = "读取 [bit_start, bit_end) 覆盖的字节，超出文件的部分自动截断。"]
fn read_grayscale_bytes(
    document: &BinaryDocument,
    bit_start: u128,
    bit_end: u128,
) -> Option<Vec<u8>> {
    let byte_start = u64::try_from(bit_start / 8).ok()?;
    let byte_end = u64::try_from(bit_end.div_ceil(8))
        .ok()?
        .min(document.len());
    if byte_end <= byte_start {
        return None;
    }
    document
        .read(ByteRange::new(byte_start, byte_end - byte_start))
        .ok()
}

#[doc = "把图像窗口按 stride 降采样成反色灰度像素（0 原始值 → 白纸，max → 黑墨）。"]
#[allow(clippy::too_many_arguments)]
fn sample_grayscale_pixels(
    document: &BinaryDocument,
    bpp: usize,
    image_width: u64,
    max_val: u32,
    start_col: usize,
    start_row: usize,
    width: usize,
    height: usize,
    stride: usize,
) -> Vec<Color32> {
    let total_bits = document.len() as u128 * 8;
    let tx_count = width.div_ceil(stride);
    let ty_count = height.div_ceil(stride);
    let mut pixels = vec![Color32::BLACK; tx_count * ty_count];
    // 每个纹理行块只读取块内被采样到的若干行，避免把整块（最多 stride 行）都读一遍
    let mut sums = vec![0u32; tx_count];
    let mut counts = vec![0u32; tx_count];

    for ty in 0..ty_count {
        let row_start = start_row + ty * stride;
        let row_end = (row_start + stride).min(start_row + height);
        let sample_rows = (row_end - row_start).min(GRAYSCALE_BLOCK_SAMPLES);
        sums.fill(0);
        counts.fill(0);
        for sample in 0..sample_rows {
            // 取块内均匀分布的行，避免只取块首导致细笔画丢失
            let row = row_start + (2 * sample + 1) * (row_end - row_start) / (2 * sample_rows);
            let row_bit_start = grayscale_pixel_bit(row, start_col, image_width, bpp);
            let row_bit_end = grayscale_pixel_bit(row, start_col + width, image_width, bpp)
                .min(total_bits);
            let Some(data) = read_grayscale_bytes(document, row_bit_start, row_bit_end) else {
                continue;
            };
            for tx in 0..tx_count {
                let col_start = start_col + tx * stride;
                let col_end = (col_start + stride).min(start_col + width);
                sums[tx] += u32::from(grayscale_block_gray(
                    &data,
                    row_bit_start,
                    image_width,
                    bpp,
                    max_val,
                    row,
                    row + 1,
                    col_start,
                    col_end,
                ));
                counts[tx] += 1;
            }
        }
        for tx in 0..tx_count {
            let gray = sums[tx].checked_div(counts[tx]).unwrap_or(0) as u8;
            pixels[ty * tx_count + tx] = Color32::from_gray(255 - gray);
        }
    }
    pixels
}

#[doc = "计算一块原图像素降采样后的平均灰度，块内每个方向最多取 GRAYSCALE_BLOCK_SAMPLES 个样本。"]
#[allow(clippy::too_many_arguments)]
pub(super) fn grayscale_block_gray(
    data: &[u8],
    base_bit: u128,
    image_width: u64,
    bpp: usize,
    max_val: u32,
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
) -> u8 {
    let rows = row_end - row_start;
    let cols = col_end - col_start;
    let sample_rows = rows.min(GRAYSCALE_BLOCK_SAMPLES);
    let sample_cols = cols.min(GRAYSCALE_BLOCK_SAMPLES);
    let base_byte_bit = base_bit & !7u128;
    let mut total = 0u32;
    let mut count = 0u32;
    for sample_row in 0..sample_rows {
        // 取块内的均匀分布位置，避免只取块首导致细笔画丢失
        let row = row_start + (2 * sample_row + 1) * rows / (2 * sample_rows);
        for sample_col in 0..sample_cols {
            let col = col_start + (2 * sample_col + 1) * cols / (2 * sample_cols);
            let bit_offset = grayscale_pixel_bit(row, col, image_width, bpp);
            total += u32::from(decode_grayscale_sample(
                data,
                bit_offset - base_byte_bit,
                bpp,
                max_val,
            ));
            count += 1;
        }
    }
    // 块至少包含一个像素，样本数不为 0
    (total / count) as u8
}

#[doc = "从已读入的数据中解码指定 bit 偏移处的 bpp 位样本，映射到 0-255 灰度值。"]
pub(super) fn decode_grayscale_sample(data: &[u8], bit_offset: u128, bpp: usize, max_val: u32) -> u8 {
    // 8 位灰度是最常用的参数组合，像素总是字节对齐，直接取字节，省掉逐位拼接
    if bpp == 8 && max_val == 255 {
        return data.get((bit_offset / 8) as usize).copied().unwrap_or(0);
    }
    let byte_start = (bit_offset / 8) as usize;
    let bit_in_byte = (bit_offset % 8) as usize;
    let Some(&first_byte) = data.get(byte_start) else {
        return 0;
    };
    let mut value: u32 = 0;
    let mut collected = 0usize;
    let mut data_idx = byte_start;
    // 跳过起始 bit_in_byte 位（高位在前）
    let mut current_byte = first_byte & (0xFF >> bit_in_byte);
    let mut remaining_bits_in_byte = 8 - bit_in_byte;
    while collected < bpp {
        if remaining_bits_in_byte == 0 {
            data_idx += 1;
            let Some(&next_byte) = data.get(data_idx) else {
                break;
            };
            current_byte = next_byte;
            remaining_bits_in_byte = 8;
        }
        let take = (bpp - collected).min(remaining_bits_in_byte);
        // 从高位取 take 位
        let mask = ((1u32 << take) - 1) << (remaining_bits_in_byte - take);
        let bits = (current_byte as u32 & mask) >> (remaining_bits_in_byte - take);
        value = (value << take) | bits;
        collected += take;
        remaining_bits_in_byte -= take;
    }
    if collected == 0 {
        return 0;
    }
    // 映射到 0-255
    if max_val == 0 || value == 0 {
        return 0;
    }
    let normalized = (value as f32 / max_val as f32).clamp(0.0, 1.0);
    (normalized * 255.0).round() as u8
}
