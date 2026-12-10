//! macOS：菜单栏里的 Airhand 图标。
//!
//! macOS 26 上菜单栏右侧区放不下新的第三方状态项时，系统会把它们挤到刘海左边，
//! 并且根本不画（辅助功能里还查得到，屏幕上什么都没有）。菜单栏图标多的机器上，
//! Airhand 的托盘图标就是这样"消失"的——官方版本也一样，不是 Airhand 自己的问题。
//!
//! 这里改成自己画一个贴在菜单栏里的小窗：不占系统的状态项位置，也就不会被挤走。
//! 左键打开控制台，右键弹菜单（和托盘图标一样），按住可以拖到别的地方
//! （位置会记住，下次启动还在那儿）。

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSEvent, NSImage, NSImageScaling, NSImageView,
    NSPanel, NSScreen, NSStatusWindowLevel, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSData, NSPoint, NSRect, NSSize, NSString, NSUserDefaults};
use tauri::menu::Menu;
use tauri::{AppHandle, Manager, Wry};

/// 菜单栏图标（彩色 = 已连上服务器，灰色 = 没连上）
static PNG_ONLINE: &[u8] = include_bytes!("../icons/tray.png");
static PNG_OFFLINE: &[u8] = include_bytes!("../icons/tray_offline.png");

/// 图标大小（菜单栏高 22pt）
const ICON: f64 = 18.0;
/// 上下各留 2pt
const MARGIN: f64 = 2.0;
/// 拖动超过这么多点就算挪位置，不弹菜单
const DRAG_THRESHOLD: f64 = 3.0;
/// 记住图标横坐标的偏好名
const POS_KEY: &str = "AirhandMenuBarX";

/// 图标小窗里存的东西
struct Ivars {
    /// 当前的菜单：状态变了就换掉
    menu: RefCell<Option<Menu<Wry>>>,
    /// 弹菜单要一个窗口，用控制台的
    app: AppHandle<Wry>,
    /// 按下鼠标时记下的：鼠标在窗口里的位置 + 窗口原点在屏幕上的位置
    pressed: Cell<Option<(NSPoint, NSPoint)>>,
    /// 按下之后鼠标挪了多远
    moved: Cell<f64>,
}

define_class!(
    /// 菜单栏里的图标：显示图片；左键打开控制台，右键弹菜单，按住可以拖到别处
    #[unsafe(super(NSImageView))]
    #[name = "AirhandMenuBarIcon"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct IconView;

    impl IconView {
        #[allow(non_snake_case)]
        #[unsafe(method(mouseDown:))]
        unsafe fn mouseDown(&self, event: &NSEvent) {
            let iv = self.ivars();
            // 右键走的是另一个方法（rightMouseDown:），这里只处理左键
            let origin = self
                .window()
                .map(|w| w.frame().origin)
                .unwrap_or(NSPoint::new(0.0, 0.0));
            iv.pressed.set(Some((event.locationInWindow(), origin)));
            iv.moved.set(0.0);
        }

        #[allow(non_snake_case)]
        #[unsafe(method(rightMouseDown:))]
        unsafe fn rightMouseDown(&self, _event: &NSEvent) {
            // 右键：弹菜单（和托盘图标一样）。macOS 的右键走的是 rightMouseDown:，
            // 不会经过 mouseDown:
            tracing::info!("menu bar icon: 右键，弹菜单");
            show_menu(self);
        }

        #[allow(non_snake_case)]
        #[unsafe(method(mouseDragged:))]
        unsafe fn mouseDragged(&self, event: &NSEvent) {
            let iv = self.ivars();
            let Some((start, origin)) = iv.pressed.get() else {
                return;
            };
            let now = event.locationInWindow();
            let dx = now.x - start.x;
            let dy = now.y - start.y;
            iv.moved.set(dx.abs().max(dy.abs()));
            // 还在抖，先不动
            if iv.moved.get() < DRAG_THRESHOLD {
                return;
            }
            if let Some(w) = self.window() {
                w.setFrameOrigin(NSPoint::new(origin.x + dx, origin.y + dy));
            }
        }

        #[allow(non_snake_case)]
        #[unsafe(method(mouseUp:))]
        unsafe fn mouseUp(&self, _event: &NSEvent) {
            let iv = self.ivars();
            let moved = iv.moved.get();
            iv.pressed.set(None);
            if moved >= DRAG_THRESHOLD {
                // 拖动过：只是挪位置，记下来
                save_x(self);
                return;
            }
            // 没拖动：打开控制台
            focus_console(self);
        }
    }

    unsafe impl NSObjectProtocol for IconView {}
);

// 当前的小窗（只在主线程用）
thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

struct Overlay {
    window: Retained<NSPanel>,
    icon: Retained<IconView>,
}

/// 建菜单栏里的小窗（主线程）。
pub fn create(app: &AppHandle, menu: Menu<Wry>, online: bool, tip: &str) {
    // 改激活策略等情况下会重新建，先把旧的收起来
    remove();
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(screen) = NSScreen::mainScreen(mtm) else {
        return;
    };
    let frame = screen.frame();
    // 菜单栏右侧区（刘海右边）的最左边。没有刘海时这个区域是空的，退回到屏幕左边
    let right = screen.auxiliaryTopRightArea();
    let left = if right.size.width > 0.0 {
        right.origin.x
    } else {
        frame.origin.x
    };
    let x = match saved_x() {
        Some(v) => v.clamp(left, frame.origin.x + frame.size.width - ICON - 60.0),
        None => left + 4.0,
    };
    let y = frame.origin.y + frame.size.height - ICON - MARGIN;
    let rect = NSRect::new(NSPoint::new(x, y), NSSize::new(ICON, ICON));

    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        mtm.alloc(),
        rect,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // 和菜单栏里的图标一样高，在所有桌面、全屏应用里都跟着
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setHasShadow(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setIgnoresMouseEvents(false);

    let ivars = Ivars {
        menu: RefCell::new(Some(menu)),
        app: app.clone(),
        pressed: Cell::new(None),
        moved: Cell::new(0.0),
    };
    // 用 NSImageView 的初始化（图标就是图片视图）
    let icon: Retained<IconView> = unsafe {
        msg_send![
            super(IconView::alloc(mtm).set_ivars(ivars)),
            initWithFrame: rect
        ]
    };
    icon.setImageScaling(NSImageScaling::ScaleProportionallyDown);
    panel.setContentView(Some(&icon));
    panel.orderFrontRegardless();

    OVERLAY.with(|o| {
        *o.borrow_mut() = Some(Overlay { window: panel, icon });
    });
    set_icon(online);
    set_tip(tip);
}

/// 换图标、换菜单（主线程）。
pub fn set(menu: Menu<Wry>, online: bool, tip: &str) {
    OVERLAY.with(|o| {
        let mut o = o.borrow_mut();
        let Some(overlay) = o.as_mut() else {
            return;
        };
        overlay.icon.ivars().menu.replace(Some(menu));
    });
    set_icon(online);
    set_tip(tip);
}

/// 收起来（主线程）。
pub fn remove() {
    OVERLAY.with(|o| {
        if let Some(overlay) = o.borrow_mut().take() {
            overlay.window.orderOut(None);
        }
    });
}

/// 换图标：连上服务器是彩色，没连上是灰色
fn set_icon(online: bool) {
    let bytes = if online { PNG_ONLINE } else { PNG_OFFLINE };
    let Some(img) = ns_image(bytes) else {
        return;
    };
    img.setSize(NSSize::new(ICON, ICON));
    OVERLAY.with(|o| {
        if let Some(overlay) = o.borrow().as_ref() {
            overlay.icon.setImage(Some(&img));
        }
    });
}

/// 鼠标停在图标上时提示的字
fn set_tip(tip: &str) {
    let tip = NSString::from_str(tip);
    OVERLAY.with(|o| {
        if let Some(overlay) = o.borrow().as_ref() {
            overlay.icon.setToolTip(Some(&tip));
        }
    });
}

/// PNG 字节变成图片
fn ns_image(bytes: &[u8]) -> Option<Retained<NSImage>> {
    let data = NSData::from_vec(bytes.to_vec());
    NSImage::initWithData(NSImage::alloc(), &data)
}

/// 点一下图标：打开控制台（已经是控制端时切到前台）
///
/// 被控端模式下先切到控制端：macOS 上被控端和控制端轮流运行（见 `status::HOST_WITH_CONSOLE`），
/// 控制台要连的是控制端服务（见 `console::connection`，没有控制端身份它会直接断开），
/// 不切模式的话窗口开得出来却永远连不上。切换本身会打开控制台（见 `set_mode`），
/// 从控制台切回被控端后，再点一下图标又能回到控制端。
fn focus_console(view: &IconView) {
    let app = view.ivars().app.clone();
    if app.state::<crate::AppState>().hub.borrow().mode != crate::status::Mode::Controller {
        crate::set_mode(&app, crate::status::Mode::Controller);
        return;
    }
    let Some(w) = app.get_webview_window(crate::CONSOLE) else {
        crate::open_console(&app, true);
        return;
    };
    let _ = w.unminimize();
    let _ = w.show();
    let _ = w.set_focus();
}

/// 点一下图标：弹菜单（菜单里的动作还是走 crate::on_menu）
fn show_menu(view: &IconView) {
    let iv = view.ivars();
    // 先把菜单拿出来（弹菜单时主线程还在转，状态变了会换菜单）
    let menu = iv.menu.borrow().clone();
    let Some(menu) = menu.as_ref() else {
        tracing::warn!("menu bar icon: 没有菜单");
        return;
    };
    tracing::info!("menu bar icon: 菜单 {} 项", menu.items().map(|v| v.len()).unwrap_or(0));
    let menu = menu.clone();
    let app = iv.app.clone();
    // 应用不在前台时菜单会被系统丢掉：先把自己激活，等激活完了再弹
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm).activate();
    }
    // 菜单也不能在鼠标事件里直接弹（那样会立刻被关掉）：等一会儿、等下一轮主线程再弹
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        popup_when_ready(app, menu, 0);
    });
}

/// 弹菜单需要一个窗口来承载：用控制台的窗口。控制台没开就把它开起来，等它开好了再弹
fn popup_when_ready(app: AppHandle, menu: Menu<Wry>, attempt: u32) {
    let a = app.clone();
    let m = menu.clone();
    let _ = app.run_on_main_thread(move || {
        match a.get_webview_window(crate::CONSOLE) {
            Some(host) => {
                // 菜单在鼠标所在的位置弹出来
                let r = host.popup_menu(&m);
                tracing::info!("menu bar icon: 弹菜单 {:?}", r.is_ok());
            }
            None => {
                if attempt == 0 {
                    tracing::info!("menu bar icon: 控制台没开，先打开");
                    crate::open_console(&a, true);
                }
                if attempt < 10 {
                    // 窗口是异步建的，等一会儿再试
                    let a2 = a.clone();
                    let m2 = m.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        popup_when_ready(a2, m2, attempt + 1);
                    });
                } else {
                    tracing::warn!("menu bar icon: 控制台一直没打开，菜单没弹出来");
                }
            }
        }
    });
}

/// 记住图标的位置（下次启动还在那儿）
fn save_x(view: &IconView) {
    let Some(w) = view.window() else {
        return;
    };
    let x = w.frame().origin.x;
    NSUserDefaults::standardUserDefaults()
        .setDouble_forKey(x, &NSString::from_str(POS_KEY));
}

/// 上次记住的位置
fn saved_x() -> Option<f64> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str(POS_KEY);
    if defaults.objectForKey(&key).is_none() {
        return None;
    }
    Some(defaults.doubleForKey(&key))
}
