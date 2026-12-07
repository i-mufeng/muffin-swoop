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
    pending: Option<Pending>,
}

struct Pending {
    field: Field,
    rx: mpsc::Receiver<Option<PathBuf>>,
    /// 发起的输入框已随弹窗关闭：结果到了直接丢弃，不写进之后的新草稿
    abandoned: bool,
}

impl Browse {
    /// 系统选择对话框开着时为 true（同一时间只开一个）
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// 每帧调用：`open` 说明各输入框所在的弹窗是否还开着。发起的弹窗关掉后请求作废，
    /// 系统对话框关闭时把它清掉，浏览按钮随即恢复可用
    pub fn retain(&mut self, open: impl Fn(Field) -> bool) {
        let Some(pending) = &mut self.pending else { return };
        pending.abandoned |= !open(pending.field);
        if pending.abandoned && !matches!(pending.rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            self.pending = None;
        }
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
            Ok(_) => self.pending = Some(Pending { field, rx, abandoned: false }),
            Err(error) => tracing::warn!(%error, "无法打开选择对话框"),
        }
    }

    /// 取回 `field` 的选择结果；用户取消、别的输入框的请求或已作废的请求返回 None
    pub fn take(&mut self, field: Field) -> Option<PathBuf> {
        let pending = self.pending.as_ref()?;
        if pending.field != field || pending.abandoned {
            return None;
        }
        let picked = match pending.rx.try_recv() {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟一个已打开的系统对话框；返回的发送端代表用户在对话框里的选择
    fn pending(field: Field) -> (Browse, mpsc::Sender<Option<PathBuf>>) {
        let (tx, rx) = mpsc::channel();
        (Browse { pending: Some(Pending { field, rx, abandoned: false }) }, tx)
    }

    #[test]
    fn picks_reach_the_field_that_asked_while_its_dialog_is_open() {
        let (mut browse, tx) = pending(Field::AddDir);
        browse.retain(|_| true);
        assert_eq!(browse.take(Field::AddDir), None);
        tx.send(Some(PathBuf::from("/picked"))).unwrap();
        browse.retain(|_| true);
        assert_eq!(browse.take(Field::DefaultDir), None, "别的输入框拿不到");
        assert_eq!(browse.take(Field::AddDir), Some(PathBuf::from("/picked")));
        assert!(!browse.busy());
    }

    #[test]
    fn closing_the_asking_dialog_discards_the_pick_and_frees_the_buttons() {
        let (mut browse, tx) = pending(Field::AddDir);
        // 新建窗口关了，系统对话框还开着：按钮仍禁用，同一时间只开一个对话框
        browse.retain(|field| field != Field::AddDir);
        assert!(browse.busy());
        // 新建窗口再次打开后，作废请求的结果不会写进新草稿
        tx.send(Some(PathBuf::from("/stale"))).unwrap();
        assert_eq!(browse.take(Field::AddDir), None);
        browse.retain(|_| true);
        assert!(!browse.busy(), "对话框关闭后其它浏览按钮恢复可用");
        assert_eq!(browse.take(Field::AddDir), None);
    }

    #[test]
    fn a_dialog_thread_that_died_does_not_keep_the_buttons_disabled() {
        let (mut browse, tx) = pending(Field::Scanner);
        drop(tx);
        browse.retain(|field| field != Field::Scanner);
        assert!(!browse.busy());
    }
}
