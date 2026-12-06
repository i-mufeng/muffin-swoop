//! 路径输入框旁的「浏览」：系统选择对话框在后台线程打开，界面照常刷新，结果按请求方取回。

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use egui::{Response, Ui};

use crate::theme::Palette;

/// 哪个输入框发起的选择
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    DefaultDir,
    AddDir,
    Scanner,
}

#[derive(Default)]
pub struct Browse {
    pending: Option<(Field, mpsc::Receiver<Option<PathBuf>>)>,
}

impl Browse {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// 选目录；`start` 是当前填的路径，存在时对话框从那里打开
    pub fn folder(&mut self, ctx: &egui::Context, field: Field, start: &Path) {
        self.spawn(ctx, field, start, true);
    }

    /// 选可执行文件等单个文件
    pub fn file(&mut self, ctx: &egui::Context, field: Field, start: &Path) {
        self.spawn(ctx, field, start, false);
    }

    fn spawn(&mut self, ctx: &egui::Context, field: Field, start: &Path, folder: bool) {
        if self.busy() {
            return;
        }
        let start = if folder { Some(start) } else { start.parent() }
            .filter(|dir| dir.is_absolute() && dir.is_dir())
            .map(Path::to_path_buf);
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("swoop-browse".into()).spawn(move || {
            let picked = tokio::runtime::Builder::new_current_thread().enable_all().build().ok().and_then(|rt| {
                let mut dialog = rfd::AsyncFileDialog::new();
                if let Some(dir) = start {
                    dialog = dialog.set_directory(dir);
                }
                let handle = if folder { rt.block_on(dialog.pick_folder()) } else { rt.block_on(dialog.pick_file()) };
                handle.map(|handle| handle.path().to_path_buf())
            });
            let _ = tx.send(picked);
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => self.pending = Some((field, rx)),
            Err(error) => tracing::warn!(%error, "无法打开选择对话框"),
        }
    }

    /// 取回 `field` 的选择结果；用户取消或别的输入框的请求返回 None
    pub fn take(&mut self, field: Field) -> Option<PathBuf> {
        let (owner, rx) = self.pending.as_ref()?;
        if *owner != field {
            return None;
        }
        let picked = match rx.try_recv() {
            Ok(picked) => picked,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.pending = None;
        picked
    }
}

/// 输入框右侧的浏览图标按钮；对话框开着时禁用
pub fn button(ui: &mut Ui, p: &Palette, browse: &Browse, folder: bool) -> Response {
    let (glyph, tooltip) = if folder {
        (egui_phosphor::regular::FOLDER_OPEN, swoop_i18n::tr!("选择文件夹"))
    } else {
        (egui_phosphor::regular::FILE_MAGNIFYING_GLASS, swoop_i18n::tr!("选择文件"))
    };
    ui.add_enabled_ui(!browse.busy(), |ui| super::icon_button(ui, p, glyph, tooltip)).inner
}

/// 留给浏览按钮的宽度（按钮 28 加间距）
pub fn button_width(ui: &Ui) -> f32 {
    28.0 + ui.spacing().item_spacing.x
}
