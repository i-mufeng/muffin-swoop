use std::path::PathBuf;

use super::dialog;
use crate::app::SwoopApp;
use crate::grabber_tasks::{Pick, ProjectAction};
use egui::{RichText, TextEdit};

/// 抓取进度里页面列表的最大高度，超出在列表内滚动
const PAGES_H: f32 = 160.0;

/// 路径输入框：输入内容仍对应 `path` 时保留原文（含末尾空格），`path` 被其他途径改变时跟随更新。
fn path_field(ui: &mut egui::Ui, salt: &str, path: &mut PathBuf, hint: &str, width: f32) -> egui::Response {
    let id = egui::Id::new(salt);
    let mut text = ui
        .data(|d| d.get_temp::<String>(id))
        .filter(|text| super::add_dialog::expand_tilde(text) == *path)
        .unwrap_or_else(|| path.display().to_string());
    let response = ui.add(super::field(&mut text).desired_width(width).hint_text(hint));
    if response.changed() {
        *path = super::add_dialog::expand_tilde(&text);
    }
    ui.data_mut(|d| d.insert_temp(id, text));
    response
}

impl SwoopApp {
    pub fn grabber_ui(&mut self, ctx: &egui::Context) {
        if !self.grabber.open {
            return;
        }
        let p = self.palette;
        let busy = self.grabber.busy();
        let loaded = self.grabber.snapshot.is_some();
        let mut open = true;
        let mut action = None;
        let mut pick = None;
        let mut close_project = false;
        dialog::window(swoop_i18n::tr!("站点抓取"), &p)
            .auto_sized()
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 40.0).min(720.0));
                if dialog::header(
                    ui,
                    &p,
                    egui_phosphor::regular::GLOBE,
                    swoop_i18n::tr!("站点抓取"),
                    Some(swoop_i18n::tr!("把网站镜像为可离线浏览的本地副本")),
                ) {
                    open = false;
                }
                // 主体之下的进度区高度取上一帧的实际值，主体据此让出位置，进度和底部按钮始终可见
                let progress_id = ui.id().with("grabber_progress_h");
                let has_progress = self.grabber.error.is_some() || self.grabber.snapshot.is_some();
                let below = if has_progress { ctx.data(|d| d.get_temp::<f32>(progress_id)).unwrap_or(0.0) } else { 0.0 };
                dialog::body_reserving(ui, "grabber_body", below, |ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    let config = &mut self.grabber.config;
                    const LABEL_W: f32 = 72.0;
                    dialog::group(ui, &p, None, |ui| {
                        // 已打开项目的起始网址和目录固定不变；关闭项目后才能新建。
                        dialog::field_row(ui, &p, swoop_i18n::tr!("起始网址"), LABEL_W, |ui| {
                            ui.add_enabled(
                                !loaded,
                                super::field(&mut config.start_url)
                                    .desired_width(ui.available_width())
                                    .hint_text("https://example.com/"),
                            );
                        });
                        dialog::field_row(ui, &p, swoop_i18n::tr!("项目目录"), LABEL_W, |ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if loaded {
                                    close_project |=
                                        super::icon_button(ui, &p, egui_phosphor::regular::X, swoop_i18n::tr!("关闭项目")).clicked();
                                } else if super::icon_button(ui, &p, egui_phosphor::regular::FOLDER_OPEN, swoop_i18n::tr!("选择项目目录")).clicked() {
                                    pick = Some(Pick::ProjectDir);
                                }
                                let width = ui.available_width();
                                ui.add_enabled_ui(!loaded, |ui| {
                                    path_field(ui, "grabber_output_dir", &mut config.output_dir, "", width);
                                });
                            });
                        });
                        for (label, hint, text) in [
                            (swoop_i18n::tr!("额外域名"), swoop_i18n::tr!("默认仅当前站点"), &mut self.grabber.domains_text),
                            (swoop_i18n::tr!("资源扩展名"), swoop_i18n::tr!("留空下载全部直接资源"), &mut self.grabber.extensions_text),
                        ] {
                            dialog::field_row(ui, &p, label, LABEL_W, |ui| {
                                ui.add(super::field(text).desired_width(ui.available_width()).hint_text(hint));
                            });
                        }
                    });

                    dialog::group_title(ui, &p, swoop_i18n::tr!("限制"));
                    egui::Frame::new()
                        .fill(p.group)
                        .stroke(egui::Stroke::new(1.0, p.border))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let label = |text: &str| RichText::new(text).color(p.text);
                            egui::Grid::new("grabber_limits").num_columns(4).spacing([16.0, 12.0]).min_col_width(60.0).show(ui, |ui| {
                                ui.label(label(swoop_i18n::tr!("抓取深度")));
                                ui.add(egui::DragValue::new(&mut config.max_depth).range(0..=100));
                                ui.label(label(swoop_i18n::tr!("页面与资源上限")));
                                ui.add(egui::DragValue::new(&mut config.max_pages).range(1..=100_000));
                                ui.end_row();
                                ui.label(label(swoop_i18n::tr!("同时抓取")));
                                ui.add(egui::DragValue::new(&mut config.concurrency).range(1..=16));
                                ui.label(label(swoop_i18n::tr!("请求超时")));
                                ui.add(egui::DragValue::new(&mut config.request_timeout_secs).range(1..=120).suffix(swoop_i18n::tr!(" 秒")));
                                ui.end_row();
                                ui.label(label(swoop_i18n::tr!("流量上限")));
                                let mut mib = config.max_total_bytes / (1024 * 1024);
                                if ui.add(egui::DragValue::new(&mut mib).range(1..=1024 * 1024).suffix(" MiB")).changed() {
                                    config.max_total_bytes = mib * 1024 * 1024;
                                }
                                ui.label(label(swoop_i18n::tr!("单文件上限")));
                                let mut mib = config.max_file_bytes / (1024 * 1024);
                                if ui.add(egui::DragValue::new(&mut mib).range(1..=256).suffix(" MiB")).changed() {
                                    config.max_file_bytes = mib * 1024 * 1024;
                                }
                                ui.end_row();
                                ui.label(label(swoop_i18n::tr!("重定向上限")));
                                ui.add(egui::DragValue::new(&mut config.max_redirects).range(0..=20));
                                ui.label(label(swoop_i18n::tr!("站点规则")));
                                crate::ui::checkbox(ui, &mut config.respect_robots, swoop_i18n::tr!("遵循 robots.txt"));
                                ui.end_row();
                            });
                        });
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new(RichText::new(swoop_i18n::tr!("资源与排除规则")).color(p.text_muted)).id_salt("grabber_rules").show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            crate::ui::checkbox(ui, &mut config.capture.scripts, swoop_i18n::tr!("脚本文件"));
                            crate::ui::checkbox(ui, &mut config.capture.media, swoop_i18n::tr!("音视频与字幕"));
                            crate::ui::checkbox(ui, &mut config.capture.embedded_documents, swoop_i18n::tr!("嵌入页面与文档"));
                            crate::ui::checkbox(ui, &mut config.capture.manifests, swoop_i18n::tr!("网页清单"));
                            crate::ui::checkbox(ui, &mut config.capture.lazy_images, swoop_i18n::tr!("懒加载图片"));
                            crate::ui::checkbox(ui, &mut config.capture.sitemaps, swoop_i18n::tr!("站点地图中的页面"))
                                .on_hover_text(swoop_i18n::tr!("读取 robots.txt 声明的站点地图（没有则读取 /sitemap.xml），把其中的页面加入抓取。"));
                        });
                        crate::ui::checkbox(ui, &mut config.capture.strip_scripts_from_mirror, swoop_i18n::tr!("从镜像移除 script 元素"))
                            .on_hover_text(swoop_i18n::tr!("仅移除 script 标签，不是 HTML 安全过滤器；事件属性等仍会保留。"));
                        ui.add(TextEdit::multiline(&mut self.grabber.exclusions_text).desired_rows(2).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(10, 8))
                            .hint_text(swoop_i18n::tr!("排除 URL，每行一条，例如 /logout* 或 */tracking/*")))
                            .on_hover_text(swoop_i18n::tr!("* 匹配任意字符，? 匹配一个字节。以 / 开头匹配路径与查询，其他规则匹配完整 URL。"));
                    });
                    egui::CollapsingHeader::new(RichText::new(swoop_i18n::tr!("动态页面")).color(p.text_muted)).id_salt("grabber_render").show(ui, |ui| {
                        let toggled = crate::ui::checkbox(ui, &mut config.render.enabled, swoop_i18n::tr!("使用隔离浏览器渲染"))
                            .on_hover_text(swoop_i18n::tr!("运行所选 Chromium 浏览器，使用临时用户目录，不读取已登录浏览器的数据。浏览器流量单独计数。HTTPS 仅限制目标域与端口，无法检查加密请求路径的 robots 或排除规则。"))
                            .changed();
                        if toggled
                            && config.render.enabled
                            && config.render.executable.as_os_str().is_empty()
                            && let Some(browser) = swoop_grabber::detect_browser()
                        {
                            config.render.executable = browser;
                        }
                        if config.render.enabled {
                            egui::Grid::new("grabber_render_config").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                                ui.label("Chrome / Edge / Chromium");
                                ui.horizontal(|ui| {
                                    path_field(ui, "grabber_browser", &mut config.render.executable, swoop_i18n::tr!("浏览器可执行文件的完整路径"), 400.0);
                                    if super::icon_button(ui, &p, egui_phosphor::regular::FOLDER_OPEN, swoop_i18n::tr!("选择浏览器")).clicked() {
                                        pick = Some(Pick::Browser);
                                    }
                                });
                                ui.end_row();
                                ui.label(swoop_i18n::tr!("渲染范围"));
                                crate::ui::checkbox(ui, &mut config.render.every_html_page, swoop_i18n::tr!("每个 HTML 页面（关闭时仅首页）"));
                                ui.end_row();
                                ui.label(swoop_i18n::tr!("加载等待"));
                                ui.add(egui::DragValue::new(&mut config.render.virtual_time_ms).range(100..=60_000).suffix(" ms"));
                                ui.end_row();
                                ui.label(swoop_i18n::tr!("总超时"));
                                ui.add(egui::DragValue::new(&mut config.render.timeout_secs).range(1..=120).suffix(swoop_i18n::tr!(" 秒")));
                                ui.end_row();
                                ui.label(swoop_i18n::tr!("DOM 上限"));
                                let mut mib = config.render.max_dom_bytes / (1024 * 1024);
                                if ui.add(egui::DragValue::new(&mut mib).range(1..=64).suffix(" MiB")).changed() { config.render.max_dom_bytes = mib * 1024 * 1024; }
                                ui.end_row();
                                ui.label(swoop_i18n::tr!("浏览器流量上限"));
                                let mut mib = config.render.max_network_bytes / (1024 * 1024);
                                if ui.add(egui::DragValue::new(&mut mib).range(1..=1024 * 1024).suffix(" MiB")).changed() { config.render.max_network_bytes = mib * 1024 * 1024; }
                                ui.end_row();
                            });
                        }
                        if let Some(snapshot) = &self.grabber.snapshot {
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt("grabber_snapshot_url").selected_text(&self.grabber.snapshot_url).width(430.0).show_ui(ui, |ui| {
                                    for page in snapshot.pages.iter().filter(|page| !page.sitemap) {
                                        ui.selectable_value(&mut self.grabber.snapshot_url, page.url.clone(), &page.url);
                                    }
                                });
                                if ui.button(swoop_i18n::tr!("导入已渲染 HTML")).on_hover_text(swoop_i18n::tr!("选择保存后的 DOM 快照，然后继续抓取其中的资源；仅接受当前项目已有页面。")).clicked() {
                                    pick = Some(Pick::Snapshot);
                                }
                            });
                        }
                    });
                });
                });
                if has_progress {
                    let top = ui.cursor().top();
                    dialog::body_fixed(ui, |ui| {
                    if let Some(error) = &self.grabber.error {
                        dialog::error(ui, &p, error);
                    }
                    if let Some(snapshot) = &self.grabber.snapshot {
                        use swoop_grabber::ProjectStatus;
                        let status = match snapshot.status {
                            ProjectStatus::Ready => swoop_i18n::tr!("就绪"),
                            ProjectStatus::Running => swoop_i18n::tr!("抓取中"),
                            ProjectStatus::Complete => swoop_i18n::tr!("本轮结束"),
                            ProjectStatus::Cancelled => swoop_i18n::tr!("已停止"),
                            ProjectStatus::Limited => swoop_i18n::tr!("已达限制"),
                        };
                        ui.add_space(4.0);
                        dialog::group_title(ui, &p, swoop_i18n::tr!("项目进度"));
                        egui::Frame::new()
                            .fill(p.group)
                            .stroke(egui::Stroke::new(1.0, p.border))
                            .corner_radius(egui::CornerRadius::same(10))
                            .inner_margin(egui::Margin::same(14))
                            .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let color = match snapshot.status {
                                ProjectStatus::Running => p.accent,
                                ProjectStatus::Complete => p.success,
                                ProjectStatus::Limited => p.tint_amber,
                                _ => p.text_muted,
                            };
                            super::pill(ui, status, p.soft(color), color);
                            ui.label(RichText::new(swoop_i18n::trf!(
                                "{} 已保存 · {} 失败 · {}",
                                snapshot.downloaded(),
                                snapshot.failed(),
                                super::format::bytes(snapshot.received_bytes)
                            )).color(p.text));
                        });
                        if snapshot.rendered_network_bytes > 0 {
                            dialog::note(ui, &p, &swoop_i18n::trf!("浏览器流量：{}", super::format::bytes(snapshot.rendered_network_bytes)));
                        }
                        if let Some(entry) = &snapshot.entry_path {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if super::ghost_button(ui, &p, swoop_i18n::tr!("显示离线首页")).clicked() {
                                    super::task_list::reveal_in_file_manager(entry);
                                }
                                ui.add(
                                    egui::Label::new(RichText::new(entry.display().to_string()).size(12.0).color(p.text_muted))
                                        .truncate(),
                                );
                            });
                        }
                        ui.add_space(6.0);
                        egui::ScrollArea::vertical().id_salt("grabber_pages").max_height(PAGES_H).auto_shrink([false, true]).show(ui, |ui| {
                            for page in snapshot.pages.iter().rev().take(100) {
                                let state = match &page.state {
                                    swoop_grabber::PageState::Pending => swoop_i18n::tr!("等待"),
                                    swoop_grabber::PageState::Downloaded => swoop_i18n::tr!("已保存"),
                                    swoop_grabber::PageState::Failed(_) => swoop_i18n::tr!("失败"),
                                    swoop_grabber::PageState::Skipped(_) => swoop_i18n::tr!("跳过"),
                                };
                                let color = match &page.state {
                                    swoop_grabber::PageState::Downloaded => p.success,
                                    swoop_grabber::PageState::Failed(_) => p.danger,
                                    _ => p.text_muted,
                                };
                                let response = ui
                                    .horizontal(|ui| {
                                        super::pill(ui, state, p.soft(color), color);
                                        ui.add(egui::Label::new(RichText::new(&page.url).size(12.5).color(p.text)).truncate());
                                    })
                                    .response;
                                if let swoop_grabber::PageState::Failed(error) | swoop_grabber::PageState::Skipped(error) =
                                    &page.state
                                {
                                    response.on_hover_text(error);
                                }
                            }
                        });
                            });
                    }
                    });
                    let height = ui.cursor().top() - top;
                    if (height - below).abs() > 0.5 {
                        ctx.data_mut(|d| d.insert_temp(progress_id, height));
                        ctx.request_repaint();
                    }
                }
                dialog::footer(ui, &p, |ui| {
                    ui.add_enabled_ui(!busy && !self.grabber.picking(), |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let (label, primary) = if loaded {
                            (swoop_i18n::tr!("继续抓取"), ProjectAction::Run)
                        } else {
                            (swoop_i18n::tr!("新建并开始"), ProjectAction::Create)
                        };
                        if super::primary_button(ui, &p, &format!("{}  {}", egui_phosphor::regular::PLAY, label)).clicked() {
                            action = Some(primary);
                        }
                        if super::ghost_button(ui, &p, swoop_i18n::tr!("打开已有项目")).clicked() {
                            pick = Some(Pick::OpenProject);
                        }
                        let recent = super::tool_button(
                            ui,
                            &p,
                            egui_phosphor::regular::CLOCK_COUNTER_CLOCKWISE,
                            Some(swoop_i18n::tr!("最近项目")),
                            true,
                        );
                        egui::Popup::menu(&recent).show(|ui| {
                            ui.set_min_width(260.0);
                            for path in &self.grabber.recent {
                                if ui.button(path.display().to_string()).clicked() {
                                    self.grabber.config.output_dir = path.clone();
                                    action = Some(ProjectAction::Open);
                                    ui.close();
                                }
                            }
                        });
                    });
                    if busy {
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            if super::danger_button(ui, &p, &format!("{}  {}", egui_phosphor::regular::STOP, swoop_i18n::tr!("停止抓取"))).clicked() {
                                self.grabber.stop();
                            }
                        });
                    }
                });
            });
        self.grabber.open = open;
        if close_project {
            self.grabber.close_project();
        }
        if action.is_some() || pick.is_some() {
            self.grabber.update_network(&self.engine.network_policy());
        }
        if let Some(kind) = pick {
            self.grabber.pick(kind, ctx);
        }
        if let Some(action) = action {
            self.grabber.start(action, ctx);
        }
    }
}
