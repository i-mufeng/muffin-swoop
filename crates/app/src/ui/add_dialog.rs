use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use egui::{Align, Key, Layout, Margin, Modifiers, Pos2, Rect, RichText, Vec2, ViewportCommand};
use swoop_core::{AddOptions, BrowserDownload, TaskId};

use super::{ghost_button, primary_button};
use crate::app::SwoopApp;

pub struct AddDialog {
    pub open: bool,
    pub text: String,
    pub dir: String,
    pub error: Option<String>,
    sha256: String,
    sha256_open: bool,
    imported_urls: HashSet<String>,
    want_focus: bool,
    /// 每个 RPC 调用单独确认，复用原始链接、请求头、文件名及本次探测。
    rpc: Option<crate::bridge::RpcAsk>,
    /// 来自浏览器时在标题下显示的一行说明
    browser_note: Option<String>,
    /// 浏览器交来、Swoop 还在探测的链接：交接编号 →（预览里的键，原始请求）；探测完之前不能开始下载
    browser_pending: HashMap<u64, (String, BrowserRequest)>,
    /// 浏览器交来、已探测完的链接，按预览里的键：提交时复用探测结果；关窗或撤下时丢弃应答，浏览器继续下载。
    /// 同一链接可能交来几次（对话框被挡住时用户又点了一次），每次都有自己的应答
    browser_probed: HashMap<String, Vec<BrowserProbe>>,
    /// 收到浏览器下载的时刻，窗口真正画出来时记一条耗时日志
    shown_since: Option<Instant>,
    /// 点了「开始下载」、正缩进右下角变成下载卡片
    shrink: Option<Shrink>,
    preview: Option<Result<Vec<String>, String>>,
    preview_limit: usize,
    pub queue: swoop_core::QueueId,
    pub ftp: crate::ftp_settings::FtpEditor,
    import: Option<std::sync::mpsc::Receiver<Result<Option<String>, String>>>,
    /// 独立窗口的位置（打开时按屏幕居中算一次）；`raise` 让已打开的窗口回到前台
    pos: Option<egui::Pos2>,
    raise: bool,
}

/// 同一链接可能来自不同的浏览器会话，每次只复用和探测结果配套的请求头与来源页。
struct BrowserRequest {
    url: String,
    headers: Vec<(String, String)>,
    source: BrowserDownload,
}

struct BrowserProbe {
    token: u64,
    request: BrowserRequest,
    probe: swoop_core::ProbeInfo,
    reply: Option<crate::bridge::AskReply>,
}

impl BrowserProbe {
    /// 桥接已不再等（超时或浏览器断开），浏览器正在自己下载，不能再建一份
    fn abandoned(&self) -> bool {
        self.reply.as_ref().is_some_and(|reply| !reply.waiting())
    }
}

/// 同一链接的几次浏览器交接都由这一个任务接手，浏览器那边的几份下载都取消。
/// 提交前检查过桥接还在等，但应答前它仍可能刚好超时或浏览器断开：一次都没交到时浏览器正在自己下载，
/// 删掉刚建的任务免得两边都下。返回任务是否保留
fn hand_over(engine: &swoop_core::Engine, probes: Vec<BrowserProbe>, id: TaskId) -> bool {
    let replies: Vec<_> = probes.into_iter().filter_map(|probe| probe.reply).collect();
    if replies.is_empty() {
        return true;
    }
    let mut accepted = false;
    for reply in replies {
        accepted |= reply.accept(id);
    }
    if accepted {
        return true;
    }
    match engine.remove(id, true) {
        Ok(()) => false,
        Err(error) => {
            tracing::warn!(?id, %error, "浏览器已收回下载，未能删除刚建的任务");
            true
        }
    }
}

fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("swoop-add-dialog")
}

const SIZE: Vec2 = egui::vec2(580.0, 500.0);
/// 缩进右下角的时长
const SHRINK_SECS: f64 = 0.36;

/// 「开始下载」后新建窗口不直接关：内容换成那张下载卡片，窗口边缩小边移到卡片的槽位，
/// 到位后交给真正的卡片窗口再关掉，看起来就是对话框收进了右下角
struct Shrink {
    task: TaskId,
    /// 起点：对话框的内容区（不含标题栏和边框）
    from: Rect,
    /// 外框左上角到内容区左上角的距离（标题栏、边框）；挪窗口按外框算
    inset: Vec2,
    /// 对话框建窗口时的位置；收缩期间 builder 保持不变，egui 就不会另发移动命令打乱顺序
    pos: Option<Pos2>,
    started: f64,
}

/// 收缩到 `t`（0..=1）时内容区的位置和大小：缓入缓出，位置和大小一起变
fn shrink_rect(from: Rect, to: Pos2, t: f32) -> Rect {
    let t = t.clamp(0.0, 1.0);
    let e = if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 };
    Rect::from_min_size(from.min.lerp(to, e), from.size() + (super::download_card::SIZE - from.size()) * e)
}

impl AddDialog {
    pub fn new(dir: &Path) -> Self {
        Self {
            open: false,
            text: String::new(),
            dir: dir.display().to_string(),
            error: None,
            sha256: String::new(),
            sha256_open: false,
            imported_urls: HashSet::new(),
            want_focus: false,
            rpc: None,
            browser_note: None,
            browser_pending: HashMap::new(),
            browser_probed: HashMap::new(),
            shown_since: None,
            shrink: None,
            preview: None,
            preview_limit: 0,
            queue: swoop_core::MAIN_QUEUE_ID,
            ftp: crate::ftp_settings::FtpEditor::default(),
            import: None,
            pos: None,
            raise: false,
        }
    }

    pub(crate) fn from_rpc(ask: crate::bridge::RpcAsk) -> Self {
        let options = &ask.options;
        let mut draft = Self::new(&options.dir);
        let file_name = options.file_name.as_deref().unwrap_or_default();
        let size = ask.probe.size.map(|size| format!(" · {}", super::format::bytes(size))).unwrap_or_default();
        draft.browser_note = Some(swoop_i18n::trf!("来自 aria2 RPC：{file_name}{size}"));
        draft.open_with(Some(options.url.clone()));
        draft.rpc = Some(ask);
        draft
    }

    fn urls(&self, limit: usize) -> Result<Vec<String>, String> {
        if self.rpc.is_some() { Ok(vec![self.text.clone()]) } else { crate::batch::parse(&self.text, limit) }
    }

    /// 询问模式：浏览器交来下载，Swoop 开始探测前就弹出对话框，预填链接并记住它的请求头
    pub fn begin_from_browser(
        &mut self,
        token: u64,
        url: String,
        headers: Vec<(String, String)>,
        source: BrowserDownload,
    ) {
        self.queue = swoop_core::MAIN_QUEUE_ID;
        self.browser_note = Some(swoop_i18n::tr!("来自浏览器 · 正在获取文件信息…").into());
        let key =
            crate::batch::parse(&url, 1).ok().and_then(|urls| urls.into_iter().next()).unwrap_or_else(|| url.clone());
        self.open_with(Some(url.clone()));
        self.browser_pending.insert(token, (key, BrowserRequest { url, headers, source }));
        self.shown_since.get_or_insert_with(Instant::now);
    }

    /// 探测成功：补上文件名和大小。对话框已被关掉（令牌不在了）就丢弃应答，浏览器继续下载
    pub fn finish_from_browser(
        &mut self,
        token: u64,
        probe: swoop_core::ProbeInfo,
        reply: Option<crate::bridge::AskReply>,
    ) {
        let Some((key, request)) = self.browser_pending.remove(&token) else { return };
        let file_name = &probe.file_name;
        let size =
            probe.size.or(request.source.size).map(|s| format!(" · {}", super::format::bytes(s))).unwrap_or_default();
        self.browser_note = Some(swoop_i18n::trf!("来自浏览器：{file_name}{size}"));
        self.browser_probed.entry(key).or_default().push(BrowserProbe { token, request, probe, reply });
    }

    /// 按令牌取出已探测完的那一次交接，同一链接的其它交接不受影响
    fn take_probed(&mut self, token: u64) -> Option<(String, BrowserProbe)> {
        let key = self.browser_probed.iter().find(|(_, probes)| probes.iter().any(|p| p.token == token))?.0.clone();
        let probes = self.browser_probed.get_mut(&key)?;
        let probe = probes.remove(probes.iter().position(|p| p.token == token)?);
        if probes.is_empty() {
            self.browser_probed.remove(&key);
        }
        Some((key, probe))
    }

    /// 探测失败、等待超时或浏览器断开，浏览器自己下：撤下这条链接，草稿里没别的链接就关窗。返回是否撤下了
    pub fn withdraw_from_browser(&mut self, token: u64) -> bool {
        let found = self
            .browser_pending
            .remove(&token)
            .or_else(|| self.take_probed(token).map(|(key, probe)| (key, probe.request)));
        let Some((key, request)) = found else { return false };
        // 同一链接还有别的浏览器交接在等，草稿里的这条链接和它的请求头留给那一次
        if self.browser_pending.values().any(|(pending, _)| *pending == key) || self.browser_probed.contains_key(&key) {
            return true;
        }
        let url = request.url;
        self.text = self.text.lines().filter(|line| line.trim() != url.trim()).collect::<Vec<_>>().join("\n");
        self.preview = None;
        if self.text.trim().is_empty() {
            self.close();
        } else if self.browser_pending.is_empty() {
            self.browser_note = None;
        }
        true
    }

    /// 关闭即丢弃草稿：取消（按钮、Esc、关窗）和提交成功都走这里
    fn close(&mut self) {
        self.open = false;
        self.pos = None;
        self.text.clear();
        self.preview = None;
        self.error = None;
        self.rpc = None;
        self.imported_urls.clear();
        self.browser_note = None;
        self.browser_pending.clear();
        // 丢弃还在等的应答：用户取消了，浏览器继续自己下载
        self.browser_probed.clear();
        self.shown_since = None;
        self.clear_checksum();
        self.ftp.clear_credentials();
    }

    fn text_changed(&mut self) {
        self.ftp.clear_credentials();
        self.preview = None;
        self.error = None;
    }

    fn refresh_preview(&mut self, limit: usize) {
        if self.preview.is_none() || self.preview_limit != limit {
            let preview = self.urls(limit);
            if preview.as_ref().is_ok_and(|urls| !self.accepts_checksum(urls)) {
                self.clear_checksum();
            }
            self.preview = Some(preview);
            self.preview_limit = limit;
        }
    }

    fn clear_checksum(&mut self) {
        self.sha256.clear();
        self.sha256_open = false;
    }

    fn accepts_checksum(&self, urls: &[String]) -> bool {
        self.rpc.is_none()
            && matches!(urls, [url] if !self.browser_probed.contains_key(url)
                && !self.browser_pending.values().any(|(key, _)| key == url)
                && !self.imported_urls.contains(url))
    }

    /// 同一个窗口可同时接收多次交接，先提示最早会交回浏览器的那一次。
    fn browser_deadline(&self) -> Option<Instant> {
        self.browser_probed.values().flatten().filter_map(|probe| probe.reply.as_ref()?.deadline()).min()
    }

    fn checksum_for_links(&self, urls: &[String]) -> swoop_core::Result<Option<String>> {
        if self.accepts_checksum(urls) { crate::checksum::normalize_sha256(&self.sha256) } else { Ok(None) }
    }

    fn checksum_ui(&mut self, ui: &mut egui::Ui, p: &crate::theme::Palette) -> bool {
        let mut valid = crate::checksum::normalize_sha256(&self.sha256).is_ok();
        let title = if valid {
            RichText::new(swoop_i18n::tr!("SHA-256（可选）"))
        } else {
            RichText::new(swoop_i18n::tr!("SHA-256 需为 64 位十六进制")).color(p.danger)
        };
        let header =
            egui::CollapsingHeader::new(title).id_salt("add_sha256").open(Some(self.sha256_open)).show(ui, |ui| {
                let field =
                    super::field(&mut self.sha256).font(egui::FontId::monospace(12.0)).desired_width(f32::INFINITY);
                if ui.add(field).changed() {
                    valid = crate::checksum::normalize_sha256(&self.sha256).is_ok();
                }
            });
        if header.header_response.clicked() {
            self.sha256_open = !self.sha256_open;
        }
        valid
    }

    fn retain_failed(&mut self, retry: Vec<String>, failed: Vec<String>) {
        // 成功项移出草稿后，剩余链接不得继承其 FTP 登录。
        self.ftp.clear_credentials();
        self.text = retry.join("\n");
        self.preview = None;
        self.error = Some(swoop_i18n::trf!("以下链接未能添加：\n{}", failed.join("\n")));
    }

    pub fn shrinking(&self) -> bool {
        self.shrink.is_some()
    }

    /// 截图用：预填一个链接并展开 SHA-256
    #[cfg(feature = "screenshot")]
    pub fn open_with_checksum(&mut self, url: String, sha256: &str) {
        self.open_with(Some(url));
        self.sha256 = sha256.into();
        self.sha256_open = true;
    }

    fn open_import(&mut self, text: String) {
        self.imported_urls.extend(text.lines().map(str::to_owned));
        self.open_with(Some(text));
    }

    pub fn open_with(&mut self, prefill: Option<String>) {
        self.open = true;
        self.want_focus = true;
        self.raise = true;
        self.error = None;
        self.preview = None;
        if let Some(t) = prefill {
            // A newly supplied target must never inherit a login typed for an earlier draft.
            self.clear_checksum();
            self.ftp.clear_credentials();
            if self.text.trim().is_empty() {
                self.text = t;
            } else {
                self.text.push('\n');
                self.text.push_str(&t);
            }
        }
    }
}

/// 把开头的 `~`（`~`、`~/x`，Windows 上还有 `~\x`）展开为用户目录；`~name` 不展开
pub fn expand_tilde(s: &str) -> PathBuf {
    let s = s.trim();
    let separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    if let Some(rest) = s.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(separator))
        && let Some(home) = dirs::home_dir()
    {
        // 去掉开头的分隔符再拼：`\Downloads` 这样有根的路径会把用户目录整个换掉
        return home.join(rest.trim_start_matches(separator));
    }
    PathBuf::from(s)
}

/// 用户填写的保存目录：去掉首尾空白、展开 `~`，只接受绝对路径（相对路径会落到进程的工作目录）
pub fn download_dir(s: &str) -> Result<PathBuf, &'static str> {
    let dir = expand_tilde(s);
    if dir.as_os_str().is_empty() {
        Err(swoop_i18n::tr!("请填写保存目录"))
    } else if !dir.is_absolute() {
        Err(swoop_i18n::tr!("保存目录需要填写完整路径"))
    } else {
        Ok(dir)
    }
}

impl SwoopApp {
    pub(crate) fn start_dropped_files(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        if self.add_dialog.import.is_some() {
            self.toasts.push_error(swoop_i18n::tr!("导入未开始"), swoop_i18n::tr!("另一批链接正在导入"));
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let limit = self.batch_limit;
        match std::thread::Builder::new().name("swoop-drop-import".into()).spawn(move || {
            let result = crate::link_import::read_link_files(&paths, limit).map(Some);
            let _ = tx.send(result);
            ctx.request_repaint();
        }) {
            Ok(_) => self.add_dialog.import = Some(rx),
            Err(error) => self.toasts.push_error(swoop_i18n::tr!("导入未开始"), error.to_string()),
        }
    }

    pub(crate) fn start_import(&mut self, ctx: &egui::Context, path: Option<PathBuf>) {
        if self.add_dialog.import.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let limit = self.batch_limit;
        match std::thread::Builder::new().name("swoop-link-import".into()).spawn(move || {
            let result = (|| {
                let path = match path {
                    Some(path) => path,
                    None => {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|e| e.to_string())?;
                        let Some(file) = rt.block_on(
                            rfd::AsyncFileDialog::new()
                                .set_title(swoop_i18n::tr!("导入下载链接"))
                                .add_filter(swoop_i18n::tr!("链接文件"), &["txt", "url"])
                                .pick_file(),
                        ) else {
                            return Ok(None);
                        };
                        file.path().to_path_buf()
                    }
                };
                crate::link_import::read_links(&path, limit).map(Some)
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        }) {
            Ok(_) => self.add_dialog.import = Some(rx),
            Err(error) => self.toasts.push_error(swoop_i18n::tr!("导入失败"), error.to_string()),
        }
    }

    pub fn poll_import(&mut self, _ctx: &egui::Context) {
        let result = self.add_dialog.import.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(swoop_i18n::tr!("导入任务中断").into())),
        });
        if let Some(result) = result {
            self.add_dialog.import = None;
            match result {
                Ok(Some(text)) => self.add_dialog.open_import(text),
                Ok(None) => {}
                Err(error) => self.toasts.push_error(swoop_i18n::tr!("导入失败"), error),
            }
        }
    }

    pub fn add_dialog_ui(&mut self, ctx: &egui::Context) {
        // 每个 RPC 调用单独确认，以便相同链接也能使用不同的请求头、文件名和目录。
        self.rpc_dialogs.retain(|draft| draft.rpc.as_ref().is_none_or(|ask| !ask.reply.is_closed()));
        if !self.add_dialog.open
            && !self.add_dialog.shrinking()
            && let Some(mut draft) = self.rpc_dialogs.pop_front()
        {
            std::mem::swap(&mut draft, &mut self.add_dialog);
            self.draw_add_dialog(ctx);
            std::mem::swap(&mut draft, &mut self.add_dialog);
            if draft.open || draft.shrinking() {
                self.rpc_dialogs.push_front(draft);
            }
        } else {
            self.draw_add_dialog(ctx);
        }
    }

    fn draw_add_dialog(&mut self, ctx: &egui::Context) {
        self.shrink_ui(ctx);
        if !self.add_dialog.open {
            return;
        }
        let p = self.palette;
        let mut submit = false;
        let mut cancel = false;
        let mut checksum_valid = true;

        if self.add_dialog.pos.is_none() {
            self.add_dialog.pos = super::popup::centered(ctx, SIZE, 0, self.hidden);
        }
        let builder = super::popup::builder(swoop_i18n::tr!("新建下载"), SIZE, self.add_dialog.pos);
        if std::mem::take(&mut self.add_dialog.raise) {
            ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Focus);
        }
        let pending = !self.add_dialog.browser_pending.is_empty();
        let rpc = self.add_dialog.rpc.is_some();
        let close = super::popup::show(ctx, viewport_id(), builder, &p, |ui| {
            if let Some(since) = self.add_dialog.shown_since.take() {
                tracing::info!(elapsed_ms = since.elapsed().as_millis() as u64, "浏览器下载：新建下载窗口已显示");
            }
            super::dialog::heading(
                ui,
                &p,
                egui_phosphor::regular::DOWNLOAD_SIMPLE,
                swoop_i18n::tr!("新建下载"),
                (!rpc).then_some(swoop_i18n::tr!("每行一个链接，支持 {001..010}、{a..z} 批量展开")),
            );
            if let Some(note) = &self.add_dialog.browser_note {
                ui.label(RichText::new(note).size(12.5).color(p.accent));
                ui.add_space(6.0);
            }

            super::modal_body(ui, "add_dialog_body", 50.0, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(swoop_i18n::tr!("链接")).size(12.5).strong().color(p.text_muted));
                    if rpc {
                        return;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_enabled_ui(self.add_dialog.import.is_none(), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!(
                                            "{}  {}",
                                            egui_phosphor::regular::FILE_ARROW_UP,
                                            swoop_i18n::tr!("导入链接文件…")
                                        ))
                                        .size(12.5)
                                        .color(p.accent),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.start_import(ctx, None);
                            }
                        });
                    });
                });
                let resp = ui.add(
                    egui::TextEdit::multiline(&mut self.add_dialog.text)
                        .interactive(!rpc)
                        .desired_rows(if rpc { 2 } else { 5 })
                        .desired_width(f32::INFINITY)
                        .hint_text("https://example.com/file.zip")
                        .font(egui::TextStyle::Monospace)
                        .margin(Margin::same(12)),
                );
                if resp.changed() {
                    self.add_dialog.text_changed();
                }
                if self.add_dialog.want_focus {
                    resp.request_focus();
                    self.add_dialog.want_focus = false;
                }

                if !self.add_dialog.text.trim().is_empty() {
                    self.add_dialog.refresh_preview(self.batch_limit);
                    match self.add_dialog.preview.as_ref().unwrap() {
                        Ok(_) if rpc => {}
                        Ok(urls) => {
                            egui::CollapsingHeader::new(swoop_i18n::trf!("{} 个链接 · 查看预览", urls.len())).show(
                                ui,
                                |ui| {
                                    egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                                        for url in urls.iter().take(100) {
                                            ui.add(egui::Label::new(url).truncate());
                                        }
                                        if urls.len() > 100 {
                                            ui.label(swoop_i18n::trf!("另有 {} 个链接", urls.len() - 100));
                                        }
                                    });
                                },
                            );
                            if self.add_dialog.accepts_checksum(urls) {
                                checksum_valid = self.add_dialog.checksum_ui(ui, &p);
                            }
                        }
                        Err(error) => {
                            ui.label(RichText::new(error).size(12.0).color(p.danger));
                        }
                    }
                }

                ui.add_space(10.0);
                super::dialog::group(ui, &p, None, |ui| {
                    super::dialog::field_row(ui, &p, swoop_i18n::tr!("保存到"), 64.0, |ui| {
                        use super::browse::{self, Field};
                        if let Some(dir) = self.browse.take(Field::AddDir) {
                            self.add_dialog.dir = dir.display().to_string();
                        }
                        let width = ui.available_width() - browse::button_width(ui);
                        ui.add(super::field(&mut self.add_dialog.dir).desired_width(width));
                        if browse::button(ui, &p, &self.browse, true).clicked() {
                            self.browse.folder(ui.ctx(), Field::AddDir, &expand_tilde(&self.add_dialog.dir));
                        }
                    });
                    super::dialog::field_row(ui, &p, swoop_i18n::tr!("下载队列"), 64.0, |ui| {
                        let queues = self.engine.queues();
                        if !queues.iter().any(|q| q.id == self.add_dialog.queue) {
                            self.add_dialog.queue = swoop_core::MAIN_QUEUE_ID;
                        }
                        let selected = queues.iter().find(|q| q.id == self.add_dialog.queue);
                        egui::ComboBox::from_id_salt("add_queue")
                            .width(200.0)
                            .selected_text(selected.map(super::queue_name).unwrap_or(swoop_i18n::tr!("主队列")))
                            .show_ui(ui, |ui| {
                                for q in &queues {
                                    ui.selectable_value(&mut self.add_dialog.queue, q.id, super::queue_name(q));
                                }
                            });
                        if selected.is_some_and(|q| !q.running) {
                            ui.label(
                                RichText::new(swoop_i18n::tr!("加入后等待队列启动")).size(12.0).color(p.text_muted),
                            );
                        }
                    });
                });

                if crate::completion::AUTO_INSTALL_SUPPORTED {
                    ui.add_space(6.0);
                    let mut install = self.completion.settings.auto_install;
                    if super::checkbox(ui, &mut install, swoop_i18n::tr!("运行安装包，结束后移到回收站"))
                        .on_hover_text(swoop_i18n::tr!("下载完成后由 Swoop 运行安装包；只对安装包生效"))
                        .changed()
                        && let Err(error) = self.completion.settings.set_auto_install(&self.store, install)
                    {
                        self.add_dialog.error = Some(error);
                    }
                }

                if self.categories.enabled && !rpc {
                    ui.label(RichText::new(swoop_i18n::tr!("已启用分类保存规则")).size(12.0).color(p.text_muted));
                    if let Some(Ok(urls)) = &self.add_dialog.preview {
                        let base = expand_tilde(&self.add_dialog.dir);
                        for url in urls.iter().take(3) {
                            let target = self.categories.target(&base, url, None);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(target.display().to_string()).size(12.0).color(p.text_muted),
                                )
                                .truncate(),
                            );
                        }
                    }
                }

                if let Some(Ok(urls)) = &self.add_dialog.preview
                    && urls.iter().any(|url| crate::ftp_settings::is_ftp(url))
                {
                    let implicit =
                        urls.iter().filter(|url| crate::ftp_settings::is_ftp(url)).all(|url| url.starts_with("ftps:"));
                    ui.vertical(|ui| {
                        self.add_dialog.ftp.ui(ui, &p, implicit);
                        if super::ghost_button(ui, &p, swoop_i18n::tr!("记住连接设置"))
                            .on_hover_text(swoop_i18n::tr!("用户名和密码不保存为默认值"))
                            .clicked()
                        {
                            match self.add_dialog.ftp.save_defaults(&self.engine) {
                                Ok(()) => self
                                    .toasts
                                    .push_info(swoop_i18n::tr!("FTP 设置已保存"), swoop_i18n::tr!("用于后续新建下载")),
                                Err(error) => self.add_dialog.error = Some(error),
                            }
                        }
                    });
                }

                if let Some(err) = &self.add_dialog.error {
                    ui.add_space(6.0);
                    super::dialog::error(ui, &p, err);
                }
            });
            // 按钮行贴着窗口底边
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                ui.horizontal(|ui| {
                    if pending {
                        ui.add(egui::Spinner::new().size(12.0).color(p.text_muted));
                        ui.label(RichText::new(swoop_i18n::tr!("正在获取文件信息…")).size(12.0).color(p.text_muted));
                    } else if let Some(deadline) = self.add_dialog.browser_deadline() {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let seconds = remaining.as_secs_f64().ceil() as u64;
                        ui.ctx().request_repaint_after(remaining.min(std::time::Duration::from_secs(1)));
                        ui.label(
                            RichText::new(swoop_i18n::trf!("{seconds} 秒后交回浏览器")).size(12.0).color(p.text_muted),
                        );
                    } else {
                        let hint = if cfg!(target_os = "macos") {
                            swoop_i18n::tr!("⌘↩ 开始  ·  Esc 取消")
                        } else {
                            swoop_i18n::tr!("Ctrl+Enter 开始  ·  Esc 取消")
                        };
                        ui.label(RichText::new(hint).size(12.0).color(p.text_muted));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let start = ui.add_enabled_ui(!pending && checksum_valid, |ui| {
                            primary_button(ui, &p, swoop_i18n::tr!("开始下载"))
                        });
                        if start.inner.clicked() {
                            submit = true;
                        }
                        if ghost_button(ui, &p, swoop_i18n::tr!("取消")).clicked() {
                            cancel = true;
                        }
                    });
                });
            });
            if !pending && checksum_valid && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
                submit = true;
            }
        });
        if close {
            cancel = true;
        }

        if cancel {
            self.add_dialog.close();
        } else if submit {
            self.submit_add(ctx);
        }
    }

    fn submit_add(&mut self, ctx: &egui::Context) {
        let dir = match download_dir(&self.add_dialog.dir) {
            Ok(dir) => dir,
            Err(error) => {
                self.add_dialog.error = Some(error.into());
                return;
            }
        };
        let rpc = self.add_dialog.rpc.is_some();
        let urls = match self.add_dialog.urls(self.batch_limit) {
            Ok(urls) => urls,
            Err(error) => {
                self.add_dialog.error = Some(error);
                return;
            }
        };

        let Ok(mut sha256) = self.add_dialog.checksum_for_links(&urls) else {
            self.add_dialog.sha256_open = true;
            return;
        };
        if let Err(error) = self.add_dialog.ftp.validate_batch(&urls) {
            self.add_dialog.error = Some(error);
            return;
        }

        let mut failed = Vec::new();
        let mut retry = Vec::new();
        let mut started = Vec::new();
        for url in urls {
            let mut probed = self.add_dialog.browser_probed.remove(&url).unwrap_or_default();
            let from_browser = !probed.is_empty();
            probed.retain(|probe| !probe.abandoned());
            if from_browser && probed.is_empty() {
                continue;
            }
            let (headers, file_name) = if let Some(browser) = probed.first() {
                (browser.request.headers.clone(), Some(browser.probe.file_name.clone()))
            } else if let Some(ask) = &self.add_dialog.rpc {
                (ask.options.headers.clone(), ask.options.file_name.clone())
            } else {
                (Vec::new(), None)
            };
            // RPC 交来的目录已按分类规则选好（或由调用方指定），这里不再归类
            let (target_dir, route_base) =
                if rpc { (dir.clone(), None) } else { self.categories.placement(&dir, &url, file_name.as_deref()) };
            let sha256 = sha256.take();
            let options = AddOptions { url: url.clone(), dir: target_dir, file_name, headers, route_base, sha256 };
            let result = if crate::ftp_settings::is_ftp(&url) {
                self.add_dialog.ftp.prepare(&url).and_then(|(ftp, credentials)| {
                    self.engine.enqueue_ftp(options, self.add_dialog.queue, ftp, credentials).map_err(|e| e.to_string())
                })
            } else if let Some(browser) = probed.first() {
                // 刷新时按浏览器看到的来源和文件名匹配，实际下载仍复用本次探测。
                self.engine
                    .enqueue_browser_download(
                        options,
                        self.add_dialog.queue,
                        browser.request.source.clone(),
                        Some(browser.probe.clone()),
                    )
                    .map_err(|e| e.to_string())
            } else if let Some(ask) = &self.add_dialog.rpc {
                self.engine.enqueue_probed(options, self.add_dialog.queue, ask.probe.clone()).map_err(|e| e.to_string())
            } else {
                self.engine.enqueue(options, self.add_dialog.queue).map_err(|e| e.to_string())
            };
            match result {
                Ok(id) => {
                    if let Some(ask) = self.add_dialog.rpc.take() {
                        // 调用方已断开也保留任务：用户在对话框里确认过
                        let _ = ask.reply.send(id);
                    }
                    let browser_name = probed.first().map(|b| b.probe.file_name.clone());
                    if hand_over(&self.engine, probed, id) {
                        started.push(id)
                    } else {
                        let name = browser_name.unwrap_or(url);
                        self.toasts.push_info(swoop_i18n::tr!("已交还浏览器下载"), name);
                    }
                }
                Err(e) => {
                    // 浏览器那边仍在等，用户可以重试或取消
                    if !probed.is_empty() {
                        self.add_dialog.browser_probed.insert(url.clone(), probed);
                    }
                    failed.push(format!("{url}\n  {e}"));
                    retry.push(url);
                }
            }
        }
        if crate::completion::AUTO_INSTALL_SUPPORTED && self.completion.settings.auto_install && !started.is_empty() {
            for id in &started {
                self.completion.mark_install(&self.store, *id);
            }
            self.toasts.push_info(
                swoop_i18n::tr!("下载完成后会运行安装包"),
                swoop_i18n::tr!("安装程序结束后，安装包会移到回收站"),
            );
        }
        // 只为单个、立即开始的下载弹进度提示；批量或等待队列的不弹
        let queue_running = self.engine.queues().iter().any(|q| q.id == self.add_dialog.queue && q.running);
        let single = match started[..] {
            [id] if queue_running => Some(id),
            _ => None,
        };
        if !rpc && self.default_dir != dir {
            self.default_dir = dir;
            self.save_settings();
        }

        if failed.is_empty() {
            // 用卡片提示时，对话框缩进右下角变成那张卡片
            if let Some(id) = single
                && !self.begin_shrink(ctx, id)
            {
                self.show_progress(ctx, id);
            }
            self.add_dialog.close();
        } else {
            if let Some(id) = single {
                self.show_progress(ctx, id);
            }
            // 保留失败项，用户再次提交时不会重复创建之前成功的任务。
            self.add_dialog.retain_failed(retry, failed);
        }
    }

    /// 让对话框开始缩进右下角；不用卡片提示、卡片排不进可见的几张或拿不到窗口位置时返回 false
    fn begin_shrink(&mut self, ctx: &egui::Context, id: TaskId) -> bool {
        if self.progress_popup != super::download_card::ProgressPopup::Card {
            return false;
        }
        let rects = ctx.input(|i| i.raw.viewports.get(&viewport_id()).map(|v| (v.inner_rect, v.outer_rect)));
        let Some((Some(inner), Some(outer))) = rects else { return false };
        if !self.cards.open_held(id) {
            return false;
        }
        let started = ctx.input(|i| i.time);
        self.add_dialog.shrink =
            Some(Shrink { task: id, from: inner, inset: inner.min - outer.min, pos: self.add_dialog.pos, started });
        true
    }

    /// 缩进右下角的每一帧：先改大小再挪位置——macOS 改内容区大小时以左下角为准，后挪位置才能让左上角落在算好的点上
    fn shrink_ui(&mut self, ctx: &egui::Context) {
        let Some(shrink) = &self.add_dialog.shrink else { return };
        let task = shrink.task;
        // 收缩途中又打开了新建窗口（⌘N 等），或卡片被挤到后面、任务没了：不缩了，直接交给卡片
        let target = self.cards.target(ctx, task);
        let (Some(target), false) = (target, self.add_dialog.open) else {
            if self.add_dialog.open {
                // 同一个窗口留给新对话框用，恢复原来的大小和位置
                let id = viewport_id();
                ctx.send_viewport_cmd_to(id, ViewportCommand::InnerSize(shrink.from.size()));
                ctx.send_viewport_cmd_to(id, ViewportCommand::OuterPosition(shrink.from.min - shrink.inset));
            }
            self.cards.release(task);
            self.add_dialog.shrink = None;
            return;
        };
        let now = ctx.input(|i| i.time);
        let t = ((now - shrink.started) / SHRINK_SECS) as f32;
        let rect = shrink_rect(shrink.from, target, t);
        let id = viewport_id();
        ctx.send_viewport_cmd_to(id, ViewportCommand::InnerSize(rect.size()));
        ctx.send_viewport_cmd_to(id, ViewportCommand::OuterPosition(rect.min - shrink.inset));
        let builder =
            super::popup::builder(swoop_i18n::tr!("新建下载"), SIZE, shrink.pos).with_min_inner_size(Vec2::ZERO);
        let snapshot = self.tasks.iter().find(|t| t.id == task).cloned().or_else(|| self.engine.snapshot_one(task));
        let history = self.engine.speed_history(task);
        let p = self.palette;
        // 卡片四周留 12，与卡片窗口一致，交接时内容不跳
        super::popup::show_with_margin(ctx, id, builder, &p, 12, |ui| {
            ui.set_opacity((t / 0.4).clamp(0.0, 1.0));
            if let Some(snapshot) = &snapshot {
                super::download_card::preview(ui, &p, snapshot, &history);
            }
        });
        if t >= 1.0 {
            self.cards.release(task);
        }
        // 卡片窗口画出来盖住对话框之后再关，不留空档
        if self.cards.settled(task) {
            self.add_dialog.shrink = None;
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swoop_core::{FtpProxyPolicy, FtpTlsMode};

    #[test]
    fn rpc_confirmation_preserves_one_uri_and_releases_caller_on_cancel() {
        let (reply, mut answer) = tokio::sync::oneshot::channel();
        let url = "https://example.test/release?pattern={1..3}";
        let mut draft = AddDialog::from_rpc(crate::bridge::RpcAsk {
            options: AddOptions {
                url: url.into(),
                dir: PathBuf::from("/downloads"),
                file_name: Some("v1.zip".into()),
                headers: vec![("Cookie".into(), "session=sample".into())],
                ..Default::default()
            },
            probe: swoop_core::ProbeInfo {
                final_url: url.parse().unwrap(),
                file_name: "release".into(),
                size: Some(32),
                resumable: true,
                etag: None,
                last_modified: None,
                content_type: None,
            },
            reply,
        });
        assert_eq!(draft.urls(10).unwrap(), [url]);
        assert_eq!(draft.dir, Path::new("/downloads").display().to_string());
        draft.refresh_preview(10);
        assert_eq!(draft.preview.as_ref().unwrap().as_ref().unwrap(), &[url]);
        let options = &draft.rpc.as_ref().unwrap().options;
        assert_eq!(options.file_name.as_deref(), Some("v1.zip"));
        assert_eq!(options.headers[0].0, "Cookie");
        assert!(!draft.accepts_checksum(&[url.into()]));
        draft.close();
        assert_eq!(answer.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Closed));
    }

    fn private_draft() -> AddDialog {
        let mut dialog = AddDialog::new(Path::new("."));
        dialog.text = "ftp://first.example.test/private.bin".into();
        dialog.ftp.username = "fixture-user".into();
        dialog.ftp.password = "fixture-password".into();
        dialog.ftp.options.username = Some("fixture-user".into());
        dialog.ftp.options.proxy = FtpProxyPolicy::Direct;
        dialog.ftp.options.tls = FtpTlsMode::Explicit;
        dialog.preview = Some(Ok(vec![dialog.text.clone()]));
        dialog.error = Some("previous draft error".into());
        dialog
    }

    fn assert_no_credentials_for_other_server(dialog: &AddDialog) {
        assert!(dialog.ftp.username.is_empty());
        assert!(dialog.ftp.password.is_empty());
        assert!(dialog.ftp.options.username.is_none());
        let target = "ftp://second.example.test/private.bin";
        dialog.ftp.validate_batch(&[target.into()]).unwrap();
        let (options, credentials) = dialog.ftp.prepare(target).unwrap();
        assert!(options.username.is_none());
        assert!(credentials.is_none());
        assert_eq!(options.proxy, FtpProxyPolicy::Direct);
        assert_eq!(options.tls, FtpTlsMode::Explicit);
    }

    #[test]
    fn tilde_expands_only_the_home_prefix() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("  ~/Downloads/x "), home.join("Downloads").join("x"));
        assert_eq!(expand_tilde("~//Downloads"), home.join("Downloads"));
        assert_eq!(expand_tilde("~other/x"), PathBuf::from("~other/x"));
        #[cfg(windows)]
        {
            assert_eq!(expand_tilde(r"~\Downloads"), home.join("Downloads"));
            assert!(expand_tilde(r"~\Downloads").starts_with(&home), "不能变成盘符根下的 \\Downloads");
        }
    }

    #[test]
    fn sha256_is_limited_to_one_resolved_download() {
        let mut draft = private_draft();
        draft.sha256 = "aB ".repeat(32);
        let urls = [draft.text.clone(), "https://other.test/file".into()];
        assert_eq!(draft.checksum_for_links(&urls[..1]).unwrap(), Some("ab".repeat(32)));
        assert_eq!(draft.checksum_for_links(&urls).unwrap(), None);
        draft.sha256 = "typo".into();
        assert!(draft.checksum_for_links(&urls[..1]).is_err());
    }

    #[test]
    fn sha256_stays_unset_for_single_browser_or_file_import() {
        let mut draft = AddDialog::new(Path::new("."));
        let url = "https://first.test/file".to_owned();
        draft.begin_from_browser(1, url.clone(), vec![], BrowserDownload::default());
        draft.finish_from_browser(1, probe("file"), None);
        draft.sha256 = "aB".repeat(32);
        assert_eq!(draft.checksum_for_links(std::slice::from_ref(&url)).unwrap(), None);
        draft.close();
        draft.open_import(url.clone());
        draft.sha256 = "aB".repeat(32);
        assert_eq!(draft.checksum_for_links(std::slice::from_ref(&url)).unwrap(), None);
        assert_eq!(draft.checksum_for_links(&["https://other.test/file".into()]).unwrap(), Some("ab".repeat(32)));
        draft.close();
        draft.open_with(Some(url.clone()));
        draft.sha256 = "cd".repeat(32);
        assert_eq!(draft.checksum_for_links(&[url]).unwrap(), Some("cd".repeat(32)));
    }

    #[test]
    fn sha256_survives_manual_url_edits_but_not_a_batch_or_new_draft() {
        let mut draft = private_draft();
        draft.sha256 = "ab".repeat(32);
        draft.sha256_open = true;
        for text in ["", "https://", "https://mirror.test/file"] {
            draft.text = text.into();
            draft.text_changed();
            draft.refresh_preview(10);
            assert_eq!(draft.sha256, "ab".repeat(32));
            assert!(draft.sha256_open);
        }
        draft.text = "https://mirror.test/{1..2}".into();
        draft.text_changed();
        draft.refresh_preview(10);
        assert!(draft.sha256.is_empty());
        assert!(!draft.sha256_open);
        let changes: [fn(&mut AddDialog); 2] = [AddDialog::close, |draft| {
            draft.open_with(Some("https://other.test/file".into()));
        }];
        for change in changes {
            let mut draft = private_draft();
            draft.sha256 = "ab".repeat(32);
            draft.sha256_open = true;
            change(&mut draft);
            assert!(draft.sha256.is_empty());
            assert!(!draft.sha256_open);
        }
    }

    #[test]
    fn download_dir_rejects_empty_and_relative_paths() {
        assert!(download_dir("").is_err());
        assert!(download_dir("   ").is_err());
        assert!(download_dir("Downloads").is_err());
        assert!(download_dir("~other").is_err());
        #[cfg(windows)]
        {
            assert!(download_dir(r"D:x").is_err(), "盘符相对路径");
            assert!(download_dir(r"\Downloads").is_err(), "没有盘符");
            assert_eq!(download_dir(r" D:\Downloads ").unwrap(), PathBuf::from(r"D:\Downloads"));
        }
        assert_eq!(download_dir("~/Downloads").unwrap(), dirs::home_dir().unwrap().join("Downloads"));
    }

    #[test]
    fn shrink_moves_and_resizes_together_into_the_card_slot() {
        let from = Rect::from_min_size(egui::pos2(400.0, 230.0), egui::vec2(580.0, 500.0));
        let to = egui::pos2(1000.0, 700.0);
        assert_eq!(shrink_rect(from, to, 0.0), from);
        let mid = shrink_rect(from, to, 0.5);
        assert_eq!(mid.min, from.min.lerp(to, 0.5), "缓入缓出的中点正好走一半");
        assert_eq!(mid.size(), (from.size() + super::super::download_card::SIZE) / 2.0);
        let end = shrink_rect(from, to, 1.2);
        assert_eq!(end, Rect::from_min_size(to, super::super::download_card::SIZE));
    }

    fn probe(name: &str) -> swoop_core::ProbeInfo {
        swoop_core::ProbeInfo {
            final_url: "https://a.test/x".parse().unwrap(),
            file_name: name.into(),
            size: Some(3),
            resumable: false,
            etag: None,
            last_modified: None,
            content_type: None,
        }
    }

    #[test]
    fn browser_identity_follows_only_its_original_draft_url() {
        let url = "https://cdn.example.test/book.zip";
        let source = BrowserDownload {
            source_page: Some("https://example.test/books/42".into()),
            file_name: Some("annex.zip".into()),
            size: Some(120),
        };
        let mut draft = AddDialog::new(Path::new("."));
        draft.begin_from_browser(1, url.into(), vec![], source);
        let mut info = probe("book.zip");
        info.size = None;
        draft.finish_from_browser(1, info, None);
        let active = &draft.browser_probed[url][0];
        assert_eq!(active.request.source.source_page.as_deref(), Some("https://example.test/books/42"));
        assert_eq!(active.request.source.file_name.as_deref(), Some("annex.zip"));
        assert_eq!(active.request.source.size, Some(120));
        assert_eq!(active.probe.file_name, "book.zip");
        assert_eq!(active.probe.size, None, "浏览器提供的大小不能用作探测结果");
        assert!(!draft.browser_probed.contains_key("https://cdn.example.test/other.zip"));
        draft.close();
        assert!(draft.browser_probed.is_empty());
    }

    #[test]
    fn browser_downloads_are_handed_back_when_cancelled_withdrawn_or_late() {
        use crate::bridge::AskReply;
        use tokio::sync::oneshot::error::TryRecvError;
        let mut dialog = AddDialog::new(Path::new("."));
        let (reply, mut answer) = AskReply::pair(None);
        dialog.begin_from_browser(1, "https://a.test/x.zip".into(), vec![], BrowserDownload::default());
        dialog.finish_from_browser(1, probe("x.zip"), Some(reply));
        assert!(dialog.browser_probed.contains_key("https://a.test/x.zip"));
        assert!(matches!(answer.try_recv(), Err(TryRecvError::Empty)), "用户决定前一直等着");
        dialog.close();
        assert!(matches!(answer.try_recv(), Err(TryRecvError::Closed)), "取消即交回浏览器");

        // 桥接等待超时：已探测完的链接也按令牌撤下，提交时不会再建一份
        let (reply, answer) = AskReply::pair(None);
        dialog.begin_from_browser(2, "https://a.test/y.zip".into(), vec![], BrowserDownload::default());
        dialog.finish_from_browser(2, probe("y.zip"), Some(reply));
        drop(answer);
        assert!(dialog.browser_probed["https://a.test/y.zip"][0].abandoned());
        assert!(dialog.withdraw_from_browser(2));
        assert!(!dialog.open && dialog.browser_probed.is_empty());

        // 对话框关掉后才到的探测结果：应答直接丢弃
        let (reply, mut answer) = AskReply::pair(None);
        dialog.finish_from_browser(3, probe("z.zip"), Some(reply));
        assert!(matches!(answer.try_recv(), Err(TryRecvError::Closed)));
    }

    #[test]
    fn browser_countdown_tracks_the_earliest_remaining_handoff() {
        use crate::bridge::AskReply;
        let mut dialog = AddDialog::new(Path::new("."));
        let early = Instant::now() + std::time::Duration::from_secs(5);
        let later = early + std::time::Duration::from_secs(5);
        let mut answers = Vec::new();
        for (token, deadline) in [(1, Some(later)), (2, None), (3, Some(early))] {
            let (reply, answer) = AskReply::pair(deadline);
            dialog.begin_from_browser(token, "https://a.test/x.zip".into(), vec![], BrowserDownload::default());
            dialog.finish_from_browser(token, probe("x.zip"), Some(reply));
            answers.push(answer);
        }
        assert_eq!(dialog.browser_deadline(), Some(early));
        assert!(dialog.withdraw_from_browser(3));
        assert_eq!(dialog.browser_deadline(), Some(later));
        assert!(dialog.withdraw_from_browser(1));
        assert_eq!(dialog.browser_deadline(), None);
        assert!(dialog.open);
    }

    #[test]
    fn repeated_browser_handoffs_of_one_link_each_keep_their_reply() {
        use crate::bridge::AskReply;
        use tokio::sync::oneshot::error::TryRecvError;
        let url = "https://a.test/x.zip";
        let mut dialog = AddDialog::new(Path::new("."));
        let mut answers = Vec::new();
        for token in 1..=3 {
            let (reply, answer) = AskReply::pair(None);
            let source = BrowserDownload {
                source_page: Some(format!("https://a.test/page/{token}")),
                file_name: Some(format!("copy-{token}.zip")),
                size: Some(123),
            };
            dialog.begin_from_browser(token, url.into(), vec![("Cookie".into(), format!("n={token}"))], source);
            dialog.finish_from_browser(token, probe("x.zip"), Some(reply));
            answers.push(answer);
        }
        assert!(
            answers.iter_mut().all(|a| matches!(a.try_recv(), Err(TryRecvError::Empty))),
            "后来的交接不能挤掉先前的应答"
        );

        // 撤下其中一次：链接和请求头留给另外两次
        assert!(dialog.withdraw_from_browser(1));
        assert!(matches!(answers[0].try_recv(), Err(TryRecvError::Closed)));
        assert!(dialog.open && dialog.text.contains(url));
        // 不能把最后一次交接的请求头或来源页带给另一次探测。
        let active = &dialog.browser_probed[url][0];
        assert_eq!(active.request.headers[0].1, "n=2");
        assert_eq!(active.request.source.source_page.as_deref(), Some("https://a.test/page/2"));
        assert_eq!(active.request.source.file_name.as_deref(), Some("copy-2.zip"));
        assert_eq!(active.probe.file_name, "x.zip");
        assert_eq!(dialog.browser_probed[url].iter().map(|p| p.token).collect::<Vec<_>>(), [2, 3]);

        // 提交：同一个任务接手剩下的每一次，浏览器那边的下载都取消
        let (_rt, engine, dir) = engine();
        let id = enqueue(&engine, &dir);
        assert!(hand_over(&engine, dialog.browser_probed.remove(url).unwrap(), id));
        assert!(answers[1..].iter_mut().all(|a| a.try_recv() == Ok(id)));
        assert!(engine.snapshot_one(id).is_some());
    }

    fn engine() -> (tokio::runtime::Runtime, swoop_core::Engine, tempfile::TempDir) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let engine = swoop_core::Engine::new(rt.handle().clone(), swoop_core::Config::default());
        (rt, engine, tempfile::tempdir().unwrap())
    }

    /// 浏览器交来的链接按对话框的提交方式入队（复用探测，不再请求）
    fn enqueue(engine: &swoop_core::Engine, dir: &tempfile::TempDir) -> TaskId {
        let options =
            AddOptions { url: "https://a.test/x.zip".into(), dir: dir.path().to_path_buf(), ..Default::default() };
        engine.enqueue_probed(options, swoop_core::MAIN_QUEUE_ID, probe("x.zip")).unwrap()
    }

    #[test]
    fn task_is_removed_when_the_browser_took_the_download_back_before_the_reply() {
        use crate::bridge::AskReply;
        let (_rt, engine, dir) = engine();
        let browser = |token, reply| BrowserProbe {
            token,
            request: BrowserRequest {
                url: "https://a.test/x.zip".into(),
                headers: vec![],
                source: BrowserDownload::default(),
            },
            probe: probe("x.zip"),
            reply,
        };

        // 检查之后、应答之前桥接超时或浏览器断开：浏览器在自己下，不留重复任务
        let id = enqueue(&engine, &dir);
        let (reply, answer) = AskReply::pair(None);
        drop(answer);
        assert!(!hand_over(&engine, vec![browser(1, Some(reply))], id));
        assert!(engine.snapshot_one(id).is_none());

        // 至少交到一次：任务保留
        let id = enqueue(&engine, &dir);
        let (gone, answer) = AskReply::pair(None);
        drop(answer);
        let (waiting, mut answer) = AskReply::pair(None);
        assert!(hand_over(&engine, vec![browser(2, Some(gone)), browser(3, Some(waiting))], id));
        assert_eq!(answer.try_recv(), Ok(id));
        assert!(engine.snapshot_one(id).is_some());

        // 旧扩展不等应答
        let id = enqueue(&engine, &dir);
        assert!(hand_over(&engine, vec![browser(4, None)], id));
        assert!(engine.snapshot_one(id).is_some());
    }

    #[test]
    fn editing_download_text_clears_previous_login_and_cached_preview() {
        let mut dialog = private_draft();
        dialog.text = "ftp://second.example.test/private.bin".into();
        dialog.text_changed();
        assert_no_credentials_for_other_server(&dialog);
        assert_eq!(dialog.text, "ftp://second.example.test/private.bin");
        assert!(dialog.preview.is_none());
        assert!(dialog.error.is_none());
    }

    #[test]
    fn cancel_discards_draft_text_and_login() {
        let mut dialog = private_draft();
        dialog.open = true;
        dialog.close();
        assert!(!dialog.open);
        assert!(dialog.text.is_empty());
        assert!(dialog.preview.is_none());
        assert!(dialog.error.is_none());
        assert_no_credentials_for_other_server(&dialog);
    }

    #[test]
    fn prefilled_target_clears_login_while_preserving_existing_draft_urls() {
        let mut dialog = private_draft();
        dialog.open_with(Some("ftp://second.example.test/private.bin".into()));
        assert_no_credentials_for_other_server(&dialog);
        assert!(dialog.open && dialog.want_focus);
        assert_eq!(dialog.text.lines().count(), 2);
        assert!(dialog.text.starts_with("ftp://first.example.test/"));
        assert!(dialog.text.ends_with("ftp://second.example.test/private.bin"));
        assert!(dialog.preview.is_none());
        assert!(dialog.error.is_none());
    }

    #[test]
    fn partial_failure_keeps_only_retry_urls_and_discards_successful_ftp_login() {
        let mut dialog = private_draft();
        let failed_url = "https://remaining.example.test/file.bin";
        dialog.text.push_str(&format!("\n{failed_url}"));
        dialog.retain_failed(vec![failed_url.into()], vec![format!("{failed_url}\n  injected insert failure")]);
        assert_no_credentials_for_other_server(&dialog);
        assert_eq!(dialog.text, failed_url);
        assert!(dialog.preview.is_none());
        assert!(dialog.error.as_deref().unwrap().contains("injected insert failure"));
        assert!(!dialog.text.contains("first.example.test"), "successful tasks must not be submitted twice");
    }
}
