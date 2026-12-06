//! 右下角吐司：剪贴板链接询问、下载完成提示。带淡入滑入/淡出动画，悬停时不计时。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Area, CornerRadius, FontId, Frame, Id, Label, Layout, Margin, Order, RichText, Sense, Stroke, vec2,
};
use swoop_core::AddOptions;

use super::{ghost_button, primary_button};
use crate::app::SwoopApp;
use crate::completion::FileAction;
use crate::fonts;
use crate::theme::R_CARD;

pub enum ToastKind {
    /// 剪贴板里检测到的链接，带「下载 / 忽略」
    Links(Vec<String>),
    /// 下载完成，带「打开 / 打开文件夹」
    Completed(PathBuf),
    /// 普通提示
    Info,
    Error,
}

pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub title: String,
    pub body: String,
    pub created: Instant,
    pub ttl: Duration,
    pub closing: bool,
    /// 错误详情已展开：展开期间不自动消失
    pub expanded: bool,
    /// 刚复制过详情，复制图标短暂换成对勾
    copied: Option<Instant>,
}

/// 保留最近三条，批量完成时淘汰旧提示，不排队补弹。
const MAX_VISIBLE: usize = 3;

#[derive(Default)]
pub struct Toasts {
    pub items: Vec<Toast>,
    next_id: u64,
}

impl Toasts {
    fn push(&mut self, kind: ToastKind, title: String, body: String, ttl: Duration) {
        if self.items.len() >= MAX_VISIBLE {
            self.items.drain(..=self.items.len() - MAX_VISIBLE);
        }
        self.next_id += 1;
        self.items.push(Toast {
            id: self.next_id,
            kind,
            title,
            body,
            created: Instant::now(),
            ttl,
            closing: false,
            expanded: false,
            copied: None,
        });
    }

    /// 已有未关闭的链接吐司时合并进去，避免连续复制时弹一排。最多留 `limit + 1` 个：多出的那个表示超过了批量上限
    pub fn push_links(&mut self, mut urls: Vec<String>, limit: usize) {
        if urls.is_empty() {
            return;
        }
        let cap = limit.saturating_add(1);
        if let Some(index) = self.items.iter().position(|t| matches!(t.kind, ToastKind::Links(_)) && !t.closing) {
            let mut toast = self.items.remove(index);
            if let ToastKind::Links(list) = &mut toast.kind {
                let mut seen: std::collections::HashSet<String> = list.iter().cloned().collect();
                for url in urls {
                    if list.len() >= cap {
                        break;
                    }
                    if seen.insert(url.clone()) {
                        list.push(url);
                    }
                }
                toast.title = links_title(list.len(), limit);
                toast.body = list.last().cloned().unwrap_or_default();
                toast.created = Instant::now();
            }
            self.items.push(toast);
            return;
        }
        urls.truncate(cap);
        let title = links_title(urls.len(), limit);
        let body = urls[0].clone();
        self.push(ToastKind::Links(urls), title, body, Duration::from_secs(12));
    }

    pub fn push_info(&mut self, title: impl Into<String>, body: impl Into<String>) {
        self.push(ToastKind::Info, title.into(), body.into(), Duration::from_secs(5));
    }

    pub fn push_completed(&mut self, title: impl Into<String>, body: impl Into<String>, path: PathBuf) {
        self.push(ToastKind::Completed(path), title.into(), body.into(), Duration::from_secs(8));
    }

    pub fn push_error(&mut self, title: impl Into<String>, body: impl Into<String>) {
        self.push(ToastKind::Error, title.into(), body.into(), Duration::from_secs(8));
    }
}

fn links_title(count: usize, limit: usize) -> String {
    match count {
        1 => swoop_i18n::tr!("检测到链接").to_string(),
        n if n > limit => swoop_i18n::trf!("检测到超过 {limit} 个链接"),
        n => swoop_i18n::trf!("检测到 {} 个链接", n),
    }
}

enum Action {
    Download(u64, Vec<String>),
    Open(u64, PathBuf, FileAction),
    Close(u64),
    Expand(u64),
    Copy(u64),
}

impl SwoopApp {
    pub fn toasts_ui(&mut self, ctx: &egui::Context) {
        if self.toasts.items.is_empty() {
            return;
        }
        let p = self.palette;
        let now = Instant::now();
        for t in &mut self.toasts.items {
            if !t.closing && now.duration_since(t.created) > t.ttl {
                t.closing = true;
            }
        }

        let mut actions: Vec<Action> = Vec::new();
        let mut hovered: Vec<u64> = Vec::new();
        let width = 360.0;

        Area::new(Id::new("toasts")).anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -48.0)).order(Order::Foreground).show(
            ctx,
            |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 8.0;
                for t in &self.toasts.items {
                    let anim = ctx.animate_bool_with_time(Id::new(("toast", t.id)), !t.closing, super::anim_secs(0.18));
                    if anim <= 0.001 {
                        continue;
                    }
                    ui.scope(|ui| {
                        ui.set_opacity(anim);
                        ui.horizontal(|ui| {
                            ui.add_space((1.0 - anim) * 28.0);
                            let frame = Frame::new()
                                .fill(p.surface)
                                .stroke(Stroke::new(1.0, p.border))
                                .corner_radius(CornerRadius::same(R_CARD))
                                .inner_margin(Margin::same(14))
                                .shadow(p.toast_shadow);
                            let resp = frame.show(ui, |ui| {
                                ui.set_width(width - 28.0);
                                // 按钮先从右往左排，正文只占剩下的宽度，长链接截断在按钮前
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    match &t.kind {
                                        ToastKind::Links(urls) => {
                                            if primary_button(ui, &p, swoop_i18n::tr!("下载")).clicked() {
                                                actions.push(Action::Download(t.id, urls.clone()));
                                            }
                                            if ghost_button(ui, &p, swoop_i18n::tr!("忽略")).clicked() {
                                                actions.push(Action::Close(t.id));
                                            }
                                            ui.add_space(10.0);
                                        }
                                        ToastKind::Completed(path) => {
                                            if primary_button(ui, &p, swoop_i18n::tr!("打开")).clicked() {
                                                actions.push(Action::Open(t.id, path.clone(), FileAction::Open));
                                            }
                                            if ghost_button(ui, &p, swoop_i18n::tr!("打开文件夹")).clicked() {
                                                actions.push(Action::Open(t.id, path.clone(), FileAction::Reveal));
                                            }
                                            ui.add_space(10.0);
                                        }
                                        ToastKind::Info | ToastKind::Error => {}
                                    }
                                    ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        let (icon, color) = match t.kind {
                                            ToastKind::Links(_) => (egui_phosphor::fill::LINK, p.accent),
                                            ToastKind::Completed(_) | ToastKind::Info => {
                                                (egui_phosphor::fill::CHECK_CIRCLE, p.success)
                                            }
                                            ToastKind::Error => (egui_phosphor::fill::WARNING_CIRCLE, p.danger),
                                        };
                                        let (rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                                        let painter = ui.painter();
                                        painter.rect_filled(rect, CornerRadius::same(8), p.soft(color));
                                        painter.text(
                                            rect.center(),
                                            Align2::CENTER_CENTER,
                                            icon,
                                            fonts::icon_fill(16.0),
                                            color,
                                        );

                                        // 错误详情可复制；多行或一行放不下时可展开
                                        let error = matches!(t.kind, ToastKind::Error) && !t.body.is_empty();
                                        let body_font = FontId::proportional(12.0);
                                        let icon_width = 28.0 + ui.spacing().item_spacing.x;
                                        let mut text_width = ui.available_width();
                                        let mut expandable = false;
                                        if error {
                                            let full = ui
                                                .painter()
                                                .layout_no_wrap(t.body.clone(), body_font.clone(), p.text_muted)
                                                .size()
                                                .x;
                                            expandable = t.body.contains('\n') || full > text_width - 2.0 * icon_width;
                                            text_width -= if expandable { 2.0 } else { 1.0 } * icon_width;
                                        }
                                        ui.allocate_ui_with_layout(
                                            vec2(text_width, 0.0),
                                            Layout::top_down(Align::Min),
                                            |ui| {
                                                ui.set_width(text_width);
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                ui.add(
                                                    Label::new(
                                                        RichText::new(&t.title).size(13.5).strong().color(p.text),
                                                    )
                                                    .truncate(),
                                                );
                                                let body = RichText::new(&t.body).font(body_font).color(p.text_muted);
                                                if t.expanded {
                                                    egui::ScrollArea::vertical()
                                                        .id_salt(("toast_body", t.id))
                                                        .max_height(160.0)
                                                        .show(ui, |ui| {
                                                            ui.add(Label::new(body).wrap().selectable(true))
                                                        });
                                                } else {
                                                    ui.add(Label::new(body).truncate());
                                                }
                                            },
                                        );
                                        if error {
                                            let (glyph, tip) = if t.copied.is_some() {
                                                (egui_phosphor::regular::CHECK, swoop_i18n::tr!("已复制"))
                                            } else {
                                                (egui_phosphor::regular::COPY, swoop_i18n::tr!("复制详情"))
                                            };
                                            if super::icon_button(ui, &p, glyph, tip).clicked() {
                                                actions.push(Action::Copy(t.id));
                                            }
                                            if expandable {
                                                let (glyph, tip) = if t.expanded {
                                                    (egui_phosphor::regular::CARET_UP, swoop_i18n::tr!("收起详情"))
                                                } else {
                                                    (egui_phosphor::regular::CARET_DOWN, swoop_i18n::tr!("展开详情"))
                                                };
                                                if super::icon_button(ui, &p, glyph, tip).clicked() {
                                                    actions.push(Action::Expand(t.id));
                                                }
                                            }
                                        }
                                    });
                                });
                            });
                            if resp.response.hovered() {
                                hovered.push(t.id);
                            }
                        });
                    });
                }
            },
        );

        // 悬停或展开着详情时暂停倒计时
        for t in &mut self.toasts.items {
            if (hovered.contains(&t.id) || t.expanded) && !t.closing {
                t.created = now;
            }
            if t.copied.is_some_and(|at| now.duration_since(at) > Duration::from_millis(1500)) {
                t.copied = None;
            }
        }
        for a in actions {
            match a {
                Action::Download(id, urls) => {
                    self.add_urls(ctx, urls);
                    self.close_toast(id);
                }
                Action::Expand(id) => {
                    if let Some(t) = self.toasts.items.iter_mut().find(|t| t.id == id) {
                        t.expanded = !t.expanded;
                    }
                }
                Action::Copy(id) => {
                    let Some(body) = self.toasts.items.iter().find(|t| t.id == id).map(|t| t.body.clone()) else {
                        continue;
                    };
                    match self.copy_text(&body) {
                        Ok(()) => {
                            if let Some(t) = self.toasts.items.iter_mut().find(|t| t.id == id) {
                                t.copied = Some(now);
                            }
                        }
                        Err(error) => self.toasts.push_error(swoop_i18n::tr!("复制失败"), error),
                    }
                }
                Action::Open(id, path, action) => {
                    self.close_toast(id);
                    if let Err(error) = self.completion.open_path(path, action) {
                        self.toasts.push_error(swoop_i18n::tr!("无法打开"), error);
                    }
                }
                Action::Close(id) => self.close_toast(id),
            }
        }
        // 淡出完成后移除
        self.toasts.items.retain(|t| {
            !(t.closing && ctx.animate_bool_with_time(Id::new(("toast", t.id)), false, super::anim_secs(0.18)) <= 0.001)
        });
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn close_toast(&mut self, id: u64) {
        if let Some(t) = self.toasts.items.iter_mut().find(|t| t.id == id) {
            t.closing = true;
        }
    }

    /// 按默认目录（启用分类时按分类子目录）添加一组链接；失败的汇总成一条错误吐司
    pub fn add_urls(&mut self, ctx: &egui::Context, urls: Vec<String>) {
        // 与新建对话框、拖入共用批量上限
        let limit = self.batch_limit;
        if urls.len() > limit {
            self.toasts.push_error(
                swoop_i18n::tr!("链接未添加"),
                swoop_i18n::trf!("本次最多添加 {limit} 个链接，可在设置中调整"),
            );
            return;
        }
        let mut failed = Vec::new();
        let single = urls.len() == 1;
        for url in urls {
            let (dir, route_base) = self.categories.placement(&self.default_dir, &url, None);
            match self.engine.add(AddOptions { url: url.clone(), dir, route_base, ..Default::default() }) {
                Ok(id) if single => {
                    self.show_progress(ctx, id);
                }
                Ok(_) => {}
                Err(e) => failed.push(format!("{url}: {e}")),
            }
        }
        if !failed.is_empty() {
            self.toasts.push_error(swoop_i18n::tr!("部分链接未能添加"), failed.join("\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_keep_only_the_latest_three_notifications() {
        let mut toasts = Toasts::default();
        for number in 0..100 {
            toasts.push_info("下载完成", number.to_string());
            assert!(toasts.items.len() <= MAX_VISIBLE);
        }
        assert_eq!(toasts.items.iter().map(|t| t.body.as_str()).collect::<Vec<_>>(), ["97", "98", "99"]);
        toasts.items[0].closing = true;
        toasts.push_error("下载失败", "100");
        assert_eq!(toasts.items.iter().map(|t| t.body.as_str()).collect::<Vec<_>>(), ["98", "99", "100"]);
    }

    #[test]
    fn mixed_notifications_share_the_same_limit_and_links_still_merge() {
        let mut toasts = Toasts::default();
        toasts.push_info("提示", "first");
        toasts.push_completed("完成", "second", PathBuf::from("second.zip"));
        toasts.push_error("失败", "third");
        toasts.push_links(vec!["https://example.com/a".into()], 1000);
        toasts.push_links(vec!["https://example.com/b".into()], 1000);
        assert_eq!(toasts.items.len(), MAX_VISIBLE);
        assert_eq!(toasts.items[0].body, "second");
        assert!(matches!(&toasts.items[2].kind, ToastKind::Links(urls) if urls.len() == 2));
        toasts.push_error("失败", "new error");
        toasts.push_links(vec!["https://example.com/c".into()], 1000);
        assert!(matches!(&toasts.items[2].kind, ToastKind::Links(urls) if urls.len() == 3));
        assert_eq!(toasts.items[1].body, "new error");
    }

    #[test]
    fn merged_links_stop_one_past_the_batch_limit() {
        let mut toasts = Toasts::default();
        let urls = |range: std::ops::Range<usize>| range.map(|i| format!("https://example.com/{i}")).collect();
        toasts.push_links(urls(0..3), 5);
        toasts.push_links(urls(2..4), 5);
        assert!(matches!(&toasts.items[0].kind, ToastKind::Links(list) if list.len() == 4));
        toasts.push_links(urls(0..50_000), 5);
        let ToastKind::Links(list) = &toasts.items[0].kind else { panic!() };
        assert_eq!(list.len(), 6, "多留一个表示超过上限");
        assert_eq!(toasts.items[0].title, links_title(6, 5));
        assert_ne!(links_title(6, 5), links_title(5, 5));
        toasts.items[0].closing = true;
        toasts.push_links(urls(0..50_000), 5);
        assert!(matches!(&toasts.items[1].kind, ToastKind::Links(list) if list.len() == 6));
    }
}
