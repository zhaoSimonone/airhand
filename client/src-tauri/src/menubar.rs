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
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSEvent, NSImage, NSImageScaling, NSImageView,
    NSPanel, NSScreen, NSStatusWindowLevel, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSData, NSInteger, NSPoint, NSRect, NSSize, NSString, NSUserDefaults};
use tauri::menu::Menu;
use tauri::{AppHandle, Manager, Wry};
use tracing::warn;

/// 菜单栏图标（彩色 = 已连上服务器，灰色 = 没连上）
static PNG_ONLINE: &[u8] = include_bytes!("../icons/tray.png");
static PNG_OFFLINE: &[u8] = include_bytes!("../icons/tray_offline.png");

/// 图标大小（菜单栏高 22pt）
const ICON: f64 = 18.0;
/// 上下各留 2pt
const MARGIN: f64 = 2.0;
/// 拖动超过这么多点就算挪位置，不弹菜单
const DRAG_THRESHOLD: f64 = 3.0;
/// 多久看一眼图标是不是还在该在的地方（见 [`revalidate`]）
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// 记住图标横坐标的偏好名
const POS_KEY: &str = "AirhandMenuBarX";
/// 记住位置时所在的显示器（`CGDirectDisplayID`）的偏好名
const SCREEN_KEY: &str = "AirhandMenuBarScreen";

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
    /// 用户自己拖过位置：拖过之后不再强行把图标按回菜单栏那一行
    dragged: Cell<bool>,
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
                iv.dragged.set(true);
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
    /// 定时检查（见 [`watch`]）只开一次
    static WATCHING: Cell<bool> = const { Cell::new(false) };
}

/// 屏幕布局的"指纹"（见 [`layout_signature`]）：每块屏的编号 + 位置和大小（取整）
type Layout = Vec<(u32, i64, i64, i64, i64)>;

struct Overlay {
    window: Retained<NSPanel>,
    icon: Retained<IconView>,
    /// 上次摆的时候屏幕布局是什么样
    layout: RefCell<Layout>,
}

/// 建菜单栏里的小窗（主线程）。
pub fn create(app: &AppHandle, menu: Menu<Wry>, online: bool, tip: &str) {
    // 改激活策略等情况下会重新建，先把旧的收起来
    remove();
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // 图标放在哪块屏、哪个横坐标（记住的位置连同它所在的屏一起读，见 [`place`]）
    let Some((screen, x)) = place(mtm) else {
        return;
    };
    let frame = screen.frame();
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
        dragged: Cell::new(false),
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
        *o.borrow_mut() = Some(Overlay {
            window: panel,
            icon,
            layout: RefCell::new(layout_signature(mtm)),
        });
    });
    set_icon(online);
    set_tip(tip);
    watch(app);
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
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setDouble_forKey(x, &NSString::from_str(POS_KEY));
    // 横坐标是全局坐标：得连"在哪块屏上"一起记，否则换屏后 y 按主屏算、x 却是另一块屏的，
    // 图标会飘到别的屏幕上去（见 [`place`]）
    if let Some(screen) = w.screen() {
        defaults.setInteger_forKey(screen.CGDirectDisplayID() as NSInteger, &NSString::from_str(SCREEN_KEY));
    }
}

/// 上次记住的位置
fn saved_x() -> Option<f64> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str(POS_KEY);
    defaults.objectForKey(&key)?;
    Some(defaults.doubleForKey(&key))
}

/// 上次记住位置时所在的显示器（`CGDirectDisplayID`）；没记过就是 `None`
fn saved_screen() -> Option<u32> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str(SCREEN_KEY);
    defaults.objectForKey(&key)?;
    Some(defaults.integerForKey(&key) as u32)
}

/// 按显示器编号找屏幕（编号是 `CGDirectDisplayID`，拔掉再插回来还是同一个）
fn screen_with_id(mtm: MainThreadMarker, id: u32) -> Option<Retained<NSScreen>> {
    let screens = NSScreen::screens(mtm);
    (0..screens.count()).find_map(|i| {
        let s = screens.objectAtIndex(i);
        (s.CGDirectDisplayID() == id).then_some(s)
    })
}

/// 主屏（菜单栏所在的那块屏）。
///
/// 不能用 [`NSScreen::mainScreen`]：它返回的是**当前有键盘焦点的窗口所在的那块屏**
/// （SDK 头文件原文 "Screen with key window"），焦点在哪块屏它就返回哪块。
/// 拿它当"主屏"算回退位置，图标就会跟着焦点跑到别的屏上去——这正是原来那个 bug 的根源。
/// `NSScreen::screens` 的第一个才是零号屏（头文件原文 "first one is zero screen"），
/// 它跟焦点无关，位置固定。
fn primary_screen(mtm: MainThreadMarker) -> Option<Retained<NSScreen>> {
    let screens = NSScreen::screens(mtm);
    (screens.count() > 0).then(|| screens.objectAtIndex(0))
}

/// 图标放在哪块屏的哪个横坐标上。
///
/// 记住的横坐标是**全局坐标**，得和它当时所在的屏配对使用：以前只记 x，y 一律按主屏算，
/// 多屏环境下（x 落在另一块屏的范围里）图标就会飘到那块屏上，用户在自己屏幕上找不到它。
/// 现在连屏一起记：屏还在就放回原处，屏不在了（拔掉了）就回到主屏的默认位置。
fn place(mtm: MainThreadMarker) -> Option<(Retained<NSScreen>, f64)> {
    let main = primary_screen(mtm)?;
    let saved = saved_x().zip(saved_screen());
    let Some((x, id)) = saved else {
        let x = default_x(&main);
        return Some((main, x));
    };
    match screen_with_id(mtm, id) {
        Some(screen) => {
            let x = clamp_x(&screen, x);
            Some((screen, x))
        }
        // 那块屏不在了：x 对现在的屏幕没有意义，回主屏的默认位置
        None => {
            warn!(display = id, "the screen the icon was on is gone; moving it back to the main screen");
            let x = default_x(&main);
            Some((main, x))
        }
    }
}

/// 这块屏上图标能放的最左边：菜单栏右侧区（刘海右边）的最左边；没有刘海时退回到屏幕左边
fn left_edge(screen: &NSScreen) -> f64 {
    let right = screen.auxiliaryTopRightArea();
    if right.size.width > 0.0 {
        right.origin.x
    } else {
        screen.frame().origin.x
    }
}

/// 默认位置：紧挨着菜单栏右侧区的左边
fn default_x(screen: &NSScreen) -> f64 {
    left_edge(screen) + 4.0
}

/// 把横坐标收进这块屏的菜单栏范围里（右边给系统图标留 60pt）
fn clamp_x(screen: &NSScreen, x: f64) -> f64 {
    let frame = screen.frame();
    x.clamp(left_edge(screen), frame.origin.x + frame.size.width - ICON - 60.0)
}

/// 屏幕布局的"指纹"：每块屏的编号 + 位置和大小（取整）。
///
/// 变了就说明拔插了显示器、改了分辨率或者重新排了位置，图标得重新摆。
fn layout_signature(mtm: MainThreadMarker) -> Layout {
    let screens = NSScreen::screens(mtm);
    (0..screens.count())
        .map(|i| {
            let s = screens.objectAtIndex(i);
            let f = s.frame();
            (
                s.CGDirectDisplayID(),
                f.origin.x as i64,
                f.origin.y as i64,
                f.size.width as i64,
                f.size.height as i64,
            )
        })
        .collect()
}

/// 图标是不是正贴在某块屏的菜单栏那一行上
fn on_menu_bar(mtm: MainThreadMarker, origin: NSPoint) -> bool {
    let screens = NSScreen::screens(mtm);
    (0..screens.count()).any(|i| {
        let f = screens.objectAtIndex(i).frame();
        let top = f.origin.y + f.size.height - ICON - MARGIN;
        (origin.y - top).abs() < 1.0
            && origin.x >= f.origin.x
            && origin.x + ICON <= f.origin.x + f.size.width
    })
}

/// 图标是不是还落在某块屏里（屏拔掉了、坐标落在屏幕外都算不在）
fn on_some_screen(mtm: MainThreadMarker, origin: NSPoint) -> bool {
    let screens = NSScreen::screens(mtm);
    (0..screens.count()).any(|i| {
        let f = screens.objectAtIndex(i).frame();
        origin.x >= f.origin.x
            && origin.x + ICON <= f.origin.x + f.size.width
            && origin.y >= f.origin.y
            && origin.y + ICON <= f.origin.y + f.size.height
    })
}

/// 图标不在该在的地方了就重新摆（主线程）。
///
/// 两种情况：
/// * 屏幕布局变了（拔插显示器、改分辨率、重新排列）——图标可能留在已经不存在的坐标上；
/// * 布局没变，但图标不在菜单栏那一行上。显示器切换的瞬间 `NSScreen` 报的几何数据
///   是半成品，`create()` 读到它就会把图标摆到屏幕中间去（2026-12-11 遇到过一次：
///   图标停在 y=834，用户在自己屏幕上怎么都找不到）。
///
/// 用户自己拖过的位置不按回去——除非它已经落在屏幕外了。
fn revalidate() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    OVERLAY.with(|o| {
        let o = o.borrow();
        let Some(overlay) = o.as_ref() else {
            return;
        };
        let iv = overlay.icon.ivars();
        // 用户正按着图标拖，别跟他抢
        if iv.pressed.get().is_some() {
            return;
        }
        let origin = overlay.window.frame().origin;
        let layout = layout_signature(mtm);
        let changed = *overlay.layout.borrow() != layout;
        if !changed && on_menu_bar(mtm, origin) {
            return;
        }
        // 布局没变、图标只是被拖到了别处：那是用户自己放的，不动它
        if !changed && iv.dragged.get() && on_some_screen(mtm, origin) {
            return;
        }
        tracing::info!(
            x = origin.x,
            y = origin.y,
            layout_changed = changed,
            "menu bar icon: 位置不对，重新摆"
        );
        iv.dragged.set(false);
        overlay.layout.replace(layout);
        let Some((screen, x)) = place(mtm) else {
            return;
        };
        let frame = screen.frame();
        let y = frame.origin.y + frame.size.height - ICON - MARGIN;
        overlay.window.setFrameOrigin(NSPoint::new(x, y));
    });
}

/// 定时检查图标的位置（只开一次）。
///
/// 没有监听 `NSApplicationDidChangeScreenParametersNotification`：那个通知只在切换
/// 那一刻发一次，此时 `NSScreen` 报的还是半成品数据，照着它重摆一样会摆歪。
/// 定时看一眼更省事，过渡期间摆歪的位置也能顺带纠正。
fn watch(app: &AppHandle) {
    if WATCHING.replace(true) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(WATCH_INTERVAL);
        // NSScreen 只能在主线程上读
        let _ = app.run_on_main_thread(revalidate);
    });
}
