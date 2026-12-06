//! 屏幕可用区域：去掉菜单栏、Dock、任务栏后的矩形，右下角的下载卡片贴着它摆，独立弹窗在它中间居中。
//! egui / winit 只给整块屏幕的尺寸，这里分平台问系统。

use egui::{Pos2, Rect, Vec2};

/// 鼠标所在屏幕的可用区域，单位是逻辑点，原点在主屏左上角（与 egui 的窗口坐标一致）。
/// 拿不到时返回 None，由调用方按主窗口所在屏幕估算。
pub fn work_area_at_cursor() -> Option<Rect> {
    platform::work_area_at_cursor()
}

/// 新建独立窗口的位置（交给 `ViewportBuilder::with_position`）：在 `anchor` 所在显示器的可用区域居中，
/// 没有 `anchor` 时用鼠标所在的显示器。`anchor` 是某个窗口里的 egui 坐标和那个窗口的 pixels_per_point，
/// `offset` 让多个同类窗口错开。拿不到显示器信息时返回 None。
pub fn centered_origin(anchor: Option<(Pos2, f32)>, size: Vec2, offset: Vec2) -> Option<Pos2> {
    platform::centered_origin(anchor, size, offset)
}

/// 在 `area` 里居中摆 `size` 大小的窗口；放不下时贴左上角，标题栏始终在屏幕内
fn place(area: Rect, size: Vec2, offset: Vec2) -> Pos2 {
    let pos = area.center() - size / 2.0 + offset;
    pos.min(area.max - size).max(area.min)
}

#[cfg(target_os = "macos")]
mod platform {
    use egui::{Pos2, Rect, Vec2, pos2, vec2};
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSEvent, NSScreen};

    /// AppKit 的全局坐标以主屏左下角为原点、y 向上；这里统一换成主屏左上角为原点、y 向下的点
    fn visible_frame(screen: &NSScreen, primary_height: f64) -> Rect {
        let v = screen.visibleFrame();
        let top = primary_height - (v.origin.y + v.size.height);
        Rect::from_min_size(pos2(v.origin.x as f32, top as f32), vec2(v.size.width as f32, v.size.height as f32))
    }

    /// 包含 AppKit 坐标 (x, y) 的屏幕，找不到时用主屏；同时返回主屏高度
    fn screen_at(mtm: MainThreadMarker, x: f64, y: f64) -> Option<(Retained<NSScreen>, f64)> {
        let screens = NSScreen::screens(mtm);
        // 第一块是主屏（带菜单栏）
        let primary = screens.firstObject()?;
        let primary_height = primary.frame().size.height;
        let screen = (0..screens.count())
            .map(|i| screens.objectAtIndex(i))
            .find(|screen| {
                let f = screen.frame();
                (f.origin.x..f.origin.x + f.size.width).contains(&x)
                    && (f.origin.y..f.origin.y + f.size.height).contains(&y)
            })
            .unwrap_or(primary);
        Some((screen, primary_height))
    }

    pub fn work_area_at_cursor() -> Option<Rect> {
        let mtm = MainThreadMarker::new()?;
        let mouse = NSEvent::mouseLocation();
        let (screen, primary_height) = screen_at(mtm, mouse.x, mouse.y)?;
        Some(visible_frame(&screen, primary_height))
    }

    pub fn centered_origin(anchor: Option<(Pos2, f32)>, size: Vec2, offset: Vec2) -> Option<Pos2> {
        let mtm = MainThreadMarker::new()?;
        let area = match anchor {
            // macOS 的窗口坐标本来就是点，与缩放无关
            Some((point, _)) => {
                let primary_height = NSScreen::screens(mtm).firstObject()?.frame().size.height;
                let (screen, primary_height) = screen_at(mtm, point.x as f64, primary_height - point.y as f64)?;
                visible_frame(&screen, primary_height)
            }
            None => work_area_at_cursor()?,
        };
        Some(super::place(area, size, offset))
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use egui::{Pos2, Rect, Vec2, pos2};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    /// winit 让进程按显示器感知 DPI，系统给的都是物理像素
    fn work_area_px(monitor: HMONITOR) -> Option<Rect> {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        let r = info.rcWork;
        Some(Rect::from_min_max(pos2(r.left as f32, r.top as f32), pos2(r.right as f32, r.bottom as f32)))
    }

    fn scale(monitor: HMONITOR) -> Option<f32> {
        let (mut dpi_x, mut dpi_y) = (96, 96);
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.ok()?;
        Some(dpi_x.max(1) as f32 / 96.0)
    }

    fn cursor() -> Option<POINT> {
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) }.ok()?;
        Some(cursor)
    }

    pub fn work_area_at_cursor() -> Option<Rect> {
        // 按该显示器的缩放换回逻辑点
        let monitor = unsafe { MonitorFromPoint(cursor()?, MONITOR_DEFAULTTONEAREST) };
        let area = work_area_px(monitor)?;
        let scale = scale(monitor)?;
        Some(Rect::from_min_max((area.min.to_vec2() / scale).to_pos2(), (area.max.to_vec2() / scale).to_pos2()))
    }

    pub fn centered_origin(anchor: Option<(Pos2, f32)>, size: Vec2, offset: Vec2) -> Option<Pos2> {
        let point = match anchor {
            Some((point, pixels_per_point)) => {
                POINT { x: (point.x * pixels_per_point).round() as i32, y: (point.y * pixels_per_point).round() as i32 }
            }
            None => cursor()?,
        };
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        let target = scale(monitor)?;
        // 先按目标显示器的像素算好位置；winit 建窗口时窗口还在主屏，按主屏缩放把逻辑坐标换成像素，所以除以主屏缩放
        let primary = scale(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) })?;
        let physical = super::place(work_area_px(monitor)?, size * target, offset * target);
        Some((physical.to_vec2() / primary).to_pos2())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use egui::{Pos2, Rect, Vec2};

    pub fn work_area_at_cursor() -> Option<Rect> {
        None
    }

    pub fn centered_origin(_anchor: Option<(Pos2, f32)>, _size: Vec2, _offset: Vec2) -> Option<Pos2> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    #[test]
    fn windows_center_inside_the_monitor_they_belong_to() {
        // 副屏在主屏右侧，左上角不是 (0, 0)
        let second = Rect::from_min_size(pos2(1920.0, 0.0), vec2(2560.0, 1400.0));
        assert_eq!(place(second, vec2(560.0, 400.0), Vec2::ZERO), pos2(1920.0 + 1000.0, 500.0));
        // 副屏在主屏上方：坐标为负
        let above = Rect::from_min_size(pos2(-200.0, -1080.0), vec2(1920.0, 1040.0));
        assert_eq!(
            place(above, vec2(520.0, 340.0), vec2(28.0, 28.0)),
            pos2(-200.0 + 700.0 + 28.0, -1080.0 + 350.0 + 28.0)
        );
    }

    #[test]
    fn oversized_or_cascaded_windows_stay_on_screen() {
        let area = Rect::from_min_size(pos2(1920.0, 0.0), vec2(1280.0, 720.0));
        assert_eq!(place(area, vec2(1400.0, 800.0), Vec2::ZERO), area.min, "比屏幕大时贴左上角");
        let cascaded = place(area, vec2(600.0, 400.0), vec2(500.0, 500.0));
        assert!(cascaded.x + 600.0 <= area.max.x && cascaded.y + 400.0 <= area.max.y);
    }
}
