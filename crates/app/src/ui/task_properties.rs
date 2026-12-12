use crate::app::SwoopApp;
use swoop_core::{TaskId, TaskProperties, TaskStatus};

pub struct TaskEditor {
    pub id: TaskId,
    url: String,
    description: String,
    sha256: String,
    limited: bool,
    kib_per_second: u64,
    error: Option<String>,
    ftp: Option<crate::ftp_settings::FtpEditor>,
    /// 由「继续」打开：登录成功后直接继续下载并关闭。
    resume_after_login: bool,
}

fn source_editable(status: &TaskStatus) -> bool {
    matches!(status, TaskStatus::Paused | TaskStatus::Failed(_) | TaskStatus::Queued)
}

fn checksum_for_save(status: &TaskStatus, draft: &str, stored: Option<&str>) -> swoop_core::Result<Option<String>> {
    if source_editable(status) {
        crate::checksum::normalize_sha256(draft)
    } else {
        Ok(stored.map(str::to_owned))
    }
}

impl SwoopApp {
    /// 继续任务。需要重新登录的 FTP 任务改为打开属性并把焦点放到密码框，回车即登录并继续。
    /// 属性弹窗在主窗口里，从卡片或进度窗口点「继续」时主窗口可能藏在托盘或被挡住，要先调出来。
    pub fn resume_task(&mut self, ctx: &egui::Context, id: TaskId) -> swoop_core::Result<()> {
        if self.engine.ftp_auth_required(id).unwrap_or(false) {
            self.show_window(ctx);
            self.edit_task(id);
            if let Some(editor) = &mut self.task_editor
                && let Some(ftp) = &mut editor.ftp
            {
                ftp.focus_password = true;
                editor.resume_after_login = true;
            }
            return Ok(());
        }
        self.engine.resume(id)
    }

    pub fn edit_task(&mut self, id: TaskId) {
        let Some(task) = self.engine.snapshot_one(id) else {
            return;
        };
        match self.engine.task_properties(id) {
            Ok(properties) => {
                self.task_editor = Some(TaskEditor {
                    id,
                    url: task.url,
                    description: properties.description,
                    sha256: properties.sha256.unwrap_or_default(),
                    limited: properties.speed_limit > 0,
                    kib_per_second: (properties.speed_limit / 1024).max(1),
                    error: None,
                    ftp: self
                        .engine
                        .ftp_task_options(id)
                        .ok()
                        .flatten()
                        .map(crate::ftp_settings::FtpEditor::from_options),
                    resume_after_login: false,
                })
            }
            Err(error) => self.toasts.push_error(swoop_i18n::tr!("读取属性失败"), error.to_string()),
        }
    }

    pub fn task_properties_ui(&mut self, ctx: &egui::Context) {
        let Some(editor) = &mut self.task_editor else {
            return;
        };
        let Some(task) = self.engine.snapshot_one(editor.id) else {
            self.task_editor = None;
            return;
        };
        let p = self.palette;
        let mut save = false;
        let mut update_url = false;
        let mut save_ftp = false;
        let mut close = false;
        let editable = source_editable(&task.status);
        let mut checksum = checksum_for_save(&task.status, &editor.sha256, task.sha256.as_deref());
        let modal = super::dialog::modal("task_properties", &p).show(ctx, |ui| {
            use super::dialog;
            ui.set_width(560.0);
            close |= dialog::header(
                ui,
                &p,
                egui_phosphor::regular::NOTE_PENCIL,
                swoop_i18n::tr!("下载属性"),
                Some(&task.file_name),
            );
            dialog::body(ui, "task_properties_body", |ui| {
                dialog::group(ui, &p, None, |ui| {
                    dialog::row_stack(ui, &p, swoop_i18n::tr!("描述"), None, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut editor.description)
                                .desired_width(f32::INFINITY)
                                .desired_rows(3)
                                .margin(egui::Margin::symmetric(10, 8))
                                .char_limit(4096),
                        );
                    });
                    dialog::row(ui, &p, swoop_i18n::tr!("任务限速"), None, |ui| {
                        super::toggle(ui, &p, &mut editor.limited);
                        ui.add_space(4.0);
                        ui.add_enabled(
                            editor.limited,
                            egui::DragValue::new(&mut editor.kib_per_second)
                                .range(1..=10 * 1024 * 1024)
                                .suffix(" KiB/s"),
                        );
                    });
                    let label = if checksum.is_err() {
                        swoop_i18n::tr!("SHA-256 需为 64 位十六进制")
                    } else if editable {
                        swoop_i18n::tr!("SHA-256（可选）")
                    } else {
                        "SHA-256"
                    };
                    dialog::row_stack(ui, &p, label, None, |ui| {
                        let font = egui::FontId::monospace(12.0);
                        if editable {
                            let field = super::field(&mut editor.sha256).font(font).desired_width(f32::INFINITY);
                            let field = if checksum.is_err() { field.text_color(p.danger) } else { field };
                            if ui.add(field).changed() {
                                checksum = checksum_for_save(&task.status, &editor.sha256, task.sha256.as_deref());
                            }
                        } else {
                            let mut stored = task.sha256.as_deref().unwrap_or("—");
                            ui.add(super::field(&mut stored).font(font).desired_width(f32::INFINITY));
                        }
                    });
                });

                dialog::group(ui, &p, None, |ui| {
                    dialog::row_stack(
                        ui,
                        &p,
                        swoop_i18n::tr!("下载地址"),
                        Some(if editable {
                            swoop_i18n::tr!("更新后重新检查续传条件")
                        } else {
                            swoop_i18n::tr!("暂停下载后可更新地址")
                        }),
                        |ui| update_url = url_row(ui, &p, &mut editor.url, &task.url, editable),
                    );
                });

                if let Some(ftp) = &mut editor.ftp {
                    dialog::group(ui, &p, None, |ui| {
                        dialog::row_stack(ui, &p, "FTP", None, |ui| {
                            ui.add_enabled_ui(editable, |ui| {
                                save_ftp = ftp.ui(ui, &p, task.url.starts_with("ftps:"));
                                ui.add_space(4.0);
                                save_ftp |=
                                    super::ghost_button(ui, &p, swoop_i18n::tr!("应用 FTP 设置与登录")).clicked();
                            });
                        });
                    });
                }
                if let Some(error) = &editor.error {
                    dialog::error(ui, &p, error);
                }
            });
            dialog::footer(ui, &p, |ui| {
                // SHA-256 不合法时按钮置灰，Enter 也不保存（下面按 checksum 守卫）
                save = ui
                    .add_enabled_ui(checksum.is_ok(), |ui| super::primary_button(ui, &p, swoop_i18n::tr!("保存属性")))
                    .inner
                    .clicked()
                    || super::dialog::enter_pressed(ui);
                close |= super::ghost_button(ui, &p, swoop_i18n::tr!("关闭")).clicked();
            });
        });
        if save && let Ok(sha256) = checksum {
            let properties = TaskProperties {
                description: editor.description.clone(),
                speed_limit: if editor.limited { editor.kib_per_second.saturating_mul(1024) } else { 0 },
                sha256: sha256.clone(),
            };
            match self.engine.set_task_properties(editor.id, properties) {
                Ok(()) => {
                    editor.sha256 = sha256.unwrap_or_default();
                    editor.error = None;
                    self.toasts.push_info(swoop_i18n::tr!("属性已保存"), &task.file_name);
                }
                Err(error) => editor.error = Some(error.to_string()),
            }
        }
        if update_url {
            match self.engine.update_task_url(editor.id, editor.url.trim(), None) {
                Ok(()) => {
                    editor.error = None;
                    editor.ftp = self
                        .engine
                        .ftp_task_options(editor.id)
                        .ok()
                        .flatten()
                        .map(crate::ftp_settings::FtpEditor::from_options);
                    self.toasts.push_info(swoop_i18n::tr!("地址已更新"), swoop_i18n::tr!("点击继续下载时检查文件"));
                }
                Err(error) => editor.error = Some(error.to_string()),
            }
        }
        if save_ftp && let Some(ftp) = &mut editor.ftp {
            let result =
                ftp.prepare(&task.url).and_then(|(options, mut credentials)| {
                    // An unchanged, blank login field preserves the current session when only transport settings change.
                    if ftp.password.is_empty()
                        && !self.engine.ftp_auth_required(editor.id).map_err(|e| e.to_string())?
                        && self.engine.ftp_task_options(editor.id).map_err(|e| e.to_string())?.is_some_and(|previous| {
                            previous.username == options.username && previous.tls == options.tls
                        })
                    {
                        credentials = None;
                    }
                    self.engine.configure_ftp_task(editor.id, options, credentials).map_err(|e| e.to_string())
                });
            match result {
                Ok(()) if editor.resume_after_login => {
                    ftp.password.clear();
                    match self.engine.resume(editor.id) {
                        Ok(()) => close = true,
                        Err(error) => editor.error = Some(error.to_string()),
                    }
                }
                Ok(()) => {
                    ftp.password.clear();
                    editor.error = None;
                    self.toasts.push_info(swoop_i18n::tr!("FTP 设置已应用"), swoop_i18n::tr!("点击继续下载"));
                }
                Err(error) => editor.error = Some(error),
            }
        }
        if close || modal.should_close() {
            self.task_editor = None;
        }
    }
}

/// 下载地址输入框和「更新地址」按钮；返回 true 表示要更新地址（点按钮，或在改过的地址里按 Enter）。
/// 这个输入框里的 Enter 由它自己用掉，不会变成底部的「保存属性」
fn url_row(ui: &mut egui::Ui, p: &crate::theme::Palette, url: &mut String, current: &str, editable: bool) -> bool {
    ui.horizontal(|ui| {
        let field = ui.add(super::field(url).desired_width(ui.available_width() - 110.0));
        let entered = field.lost_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        let can_update = editable && url.trim() != current;
        let clicked =
            ui.add_enabled_ui(can_update, |ui| super::ghost_button(ui, p, swoop_i18n::tr!("更新地址")).clicked()).inner;
        clicked || (entered && can_update)
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, RawInput};

    /// 一帧：地址行和底部 Enter 判断；返回（要更新地址，触发了「保存属性」）
    fn frame(ctx: &egui::Context, url: &mut String, events: Vec<Event>) -> (bool, bool) {
        let palette = crate::theme::Palette::light();
        let mut seen = (false, false);
        let mut output = ctx.run_ui(RawInput { events, ..Default::default() }, |ui| {
            seen.0 = super::url_row(ui, &palette, url, "https://old.test/a.zip", true);
            seen.1 = crate::ui::dialog::enter_pressed(ui);
        });
        output.textures_delta.clear();
        seen
    }

    fn tap(key: Key) -> Vec<Event> {
        [true, false]
            .map(|pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE })
            .into()
    }

    #[test]
    fn enter_in_the_address_field_updates_the_address_instead_of_saving_properties() {
        for (url, update) in [("https://new.test/a.zip", true), ("https://old.test/a.zip", false)] {
            let ctx = egui::Context::default();
            let mut url = String::from(url);
            frame(&ctx, &mut url, vec![]);
            // Tab 把焦点交给地址框
            frame(&ctx, &mut url, tap(Key::Tab));
            assert!(ctx.memory(|m| m.focused().is_some()));
            assert_eq!(frame(&ctx, &mut url, tap(Key::Enter)), (update, false), "{url}");
        }
    }

    #[test]
    fn checksum_edits_can_set_or_clear_an_idle_task() {
        let spaced = format!(" {}\t{} ", "AB".repeat(16), "cd".repeat(16));
        let expected = format!("{}{}", "ab".repeat(16), "cd".repeat(16));
        for status in [TaskStatus::Paused, TaskStatus::Queued, TaskStatus::Failed("failed".into())] {
            assert_eq!(checksum_for_save(&status, &spaced, None).unwrap(), Some(expected.clone()));
            assert_eq!(checksum_for_save(&status, " \t ", Some(&expected)).unwrap(), None);
            assert!(checksum_for_save(&status, "invalid", Some(&expected)).is_err());
        }
    }

    #[test]
    fn checksum_edits_do_not_override_the_snapshot_after_a_status_change() {
        let stored = "ab".repeat(32);
        for status in [TaskStatus::Probing, TaskStatus::Downloading, TaskStatus::FileConflict, TaskStatus::Completed] {
            assert_eq!(checksum_for_save(&status, "stale draft", Some(&stored)).unwrap(), Some(stored.clone()));
            assert_eq!(checksum_for_save(&status, &stored, None).unwrap(), None);
        }
    }
}
