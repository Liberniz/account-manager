//! iOS 账号窗口的原生装饰层（账号窗口打开时安装）：
//!
//! - 原生悬浮「‹ 账号列表」按钮：窗口一建好就在，不依赖网页加载；
//!   可拖动，位置按账号持久化（由 SessionManager 存 mobile-chrome.json）。
//! - 加载浮层：转圈 + 账号别名，页面首帧加载完淡出（直接隐藏）；
//!   加载失败（探针报 page_error）时切换为「加载失败 + 重试」。
//! - 顶部细进度条：KVO 监听 WKWebView.estimatedProgress 驱动。
//!
//! 全部用 objc2 运行时消息 + 一个 declare_class! 的事件目标类实现，
//! 不引入 objc2-ui-kit。所有对象只在主线程创建与回调。
//! 目标对象（ChromeTarget）由本模块的注册表持有（UIControl / 手势 /
//! KVO 都不保留 target），窗口关闭时必须先 uninstall 再关窗：
//! 先摘 KVO、再摘视图、最后释放 target。

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, define_class, msg_send, msg_send_id, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{NSObject, NSString};
use tauri::{AppHandle, Manager, WebviewWindow};

use crate::session_manager::SessionManager;
use std::sync::Arc;

// ---------- CoreGraphics 几何类型（本地定义 + Encode） ----------

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct CGPoint {
  x: f64,
  y: f64,
}
unsafe impl Encode for CGPoint {
  const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct CGSize {
  width: f64,
  height: f64,
}
unsafe impl Encode for CGSize {
  const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct CGRect {
  origin: CGPoint,
  size: CGSize,
}
unsafe impl Encode for CGRect {
  const ENCODING: Encoding =
    Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

impl CGRect {
  fn max_x(&self) -> f64 {
    self.origin.x + self.size.width
  }
  fn max_y(&self) -> f64 {
    self.origin.y + self.size.height
  }
}

// ---------- 事件目标类 ----------

pub struct ChromeIvars {
  app: AppHandle,
  mgr: Arc<SessionManager>,
  label: String,
  uuid: String,
  alias: String,
  webview: AtomicUsize,
  button: AtomicUsize,
  overlay: AtomicUsize,
  spinner: AtomicUsize,
  overlay_label: AtomicUsize,
  retry_button: AtomicUsize,
  progress: AtomicUsize,
  drag_origin: std::cell::Cell<(f64, f64)>,
  drag_moved: std::cell::Cell<bool>,
  last_drag_end: std::cell::Cell<Option<Instant>>,
  finished_once: std::cell::Cell<bool>,
  error_shown: std::cell::Cell<bool>,
}

fn load_ptr(v: &AtomicUsize) -> *mut AnyObject {
  v.load(Ordering::SeqCst) as *mut AnyObject
}

define_class!(
  #[unsafe(super(NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "MaamChromeTarget"]
  #[ivars = ChromeIvars]
  pub struct ChromeTarget;

  impl ChromeTarget {
    /// 返回按钮轻点：关窗回列表。拖动刚结束 350ms 内的点击吞掉
    /// （手势识别器默认会取消按钮的 touch，但多一层保险）。
    #[unsafe(method(handleBackTap:))]
    fn handle_back_tap(&self, _sender: &AnyObject) {
      let iv = self.ivars();
      if let Some(t) = iv.last_drag_end.get() {
        if t.elapsed() < std::time::Duration::from_millis(350) {
          return;
        }
      }
      let app = iv.app.clone();
      let mgr = iv.mgr.clone();
      let label = iv.label.clone();
      tauri::async_runtime::spawn(async move {
        mgr.close_mobile_account_window(&app, &label).await;
      });
    }

    /// 加载失败浮层上的「重试」：浮层切回加载态并 reload。
    #[unsafe(method(handleRetryTap:))]
    fn handle_retry_tap(&self, _sender: &AnyObject) {
      let iv = self.ivars();
      iv.error_shown.set(false);
      unsafe {
        let spinner = load_ptr(&iv.spinner);
        if !spinner.is_null() {
          let _: () = msg_send![spinner, setHidden: false];
          let _: () = msg_send![spinner, startAnimating];
        }
        let label = load_ptr(&iv.overlay_label);
        if !label.is_null() {
          let text = NSString::from_str(&iv.alias);
          let _: () = msg_send![label, setText: &*text];
        }
        let retry = load_ptr(&iv.retry_button);
        if !retry.is_null() {
          let _: () = msg_send![retry, setHidden: true];
      let _: () = msg_send![retry, setAutoresizingMask: 45usize];
        }
        let wk = load_ptr(&iv.webview);
        if !wk.is_null() {
          let _: () = msg_send![wk, reload];
        }
      }
    }

    /// 返回按钮拖动：Began 记起点，Changed 跟手（钳制在安全区内），
    /// Ended 落盘位置（按账号）。
    #[unsafe(method(handlePan:))]
    fn handle_pan(&self, recognizer: &AnyObject) {
      let iv = self.ivars();
      let button = load_ptr(&iv.button);
      if button.is_null() {
        return;
      }
      unsafe {
        let state: isize = msg_send![recognizer, state];
        let superview: *mut AnyObject = msg_send![button, superview];
        if superview.is_null() {
          return;
        }
        match state {
          1 => {
            // Began
            let frame: CGRect = msg_send![button, frame];
            iv.drag_origin.set((frame.origin.x, frame.origin.y));
            iv.drag_moved.set(false);
          }
          2 => {
            // Changed
            let t: CGPoint = msg_send![recognizer, translationInView: superview];
            if t.x.abs() > 3.0 || t.y.abs() > 3.0 {
              iv.drag_moved.set(true);
            }
            if iv.drag_moved.get() {
              let guide: *mut AnyObject = msg_send![superview, safeAreaLayoutGuide];
              if guide.is_null() {
                return;
              }
              let safe: CGRect = msg_send![guide, layoutFrame];
              let frame: CGRect = msg_send![button, frame];
              let (ox, oy) = iv.drag_origin.get();
              let max_x = (safe.max_x() - frame.size.width).max(safe.origin.x);
              let max_y = (safe.max_y() - frame.size.height).max(safe.origin.y);
              let nf = CGRect {
                origin: CGPoint {
                  x: (ox + t.x).clamp(safe.origin.x, max_x),
                  y: (oy + t.y).clamp(safe.origin.y, max_y),
                },
                size: frame.size,
              };
              let _: () = msg_send![button, setFrame: nf];
            }
          }
          3 | 4 => {
            // Ended | Cancelled
            if iv.drag_moved.get() {
              iv.last_drag_end.set(Some(Instant::now()));
              let frame: CGRect = msg_send![button, frame];
              let mgr = iv.mgr.clone();
              let uuid = iv.uuid.clone();
              let (x, y) = (frame.origin.x, frame.origin.y);
              tauri::async_runtime::spawn(async move {
                mgr.save_back_btn_position(&uuid, x, y).await;
              });
            }
            iv.drag_moved.set(false);
          }
          _ => {}
        }
      }
    }

    /// KVO：WKWebView.estimatedProgress 变化时调整进度条宽度。
    #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
    fn observe_value(
      &self,
      _key_path: &AnyObject,
      _object: &AnyObject,
      _change: &AnyObject,
      _context: *mut c_void,
    ) {
      let iv = self.ivars();
      let bar = load_ptr(&iv.progress);
      let wk = load_ptr(&iv.webview);
      if bar.is_null() || wk.is_null() {
        return;
      }
      unsafe {
        let p: f64 = msg_send![wk, estimatedProgress];
        let superview: *mut AnyObject = msg_send![bar, superview];
        if superview.is_null() {
          return;
        }
        let guide: *mut AnyObject = msg_send![superview, safeAreaLayoutGuide];
        if guide.is_null() {
          return;
        }
        let safe: CGRect = msg_send![guide, layoutFrame];
        let frame: CGRect = msg_send![bar, frame];
        let nf = CGRect {
          origin: CGPoint {
            x: safe.origin.x,
            y: safe.origin.y,
          },
          size: CGSize {
            width: safe.size.width * p.clamp(0.0, 1.0),
            height: frame.size.height,
          },
        };
        let _: () = msg_send![bar, setFrame: nf];
      }
    }

    /// 页面首次加载完成：收起浮层与进度条。
    #[unsafe(method(maamPageFinished))]
    fn page_finished(&self) {
      let iv = self.ivars();
      iv.finished_once.set(true);
      unsafe {
        let spinner = load_ptr(&iv.spinner);
        if !spinner.is_null() {
          let _: () = msg_send![spinner, stopAnimating];
        }
        let overlay = load_ptr(&iv.overlay);
        if !overlay.is_null() {
          let _: () = msg_send![overlay, setHidden: true];
        }
        let bar = load_ptr(&iv.progress);
        if !bar.is_null() {
          let _: () = msg_send![bar, setHidden: true];
        }
      }
    }

    /// 后续导航开始：只亮进度条（浮层不再出现）。
    #[unsafe(method(maamPageStarted))]
    fn page_started(&self) {
      let iv = self.ivars();
      if !iv.finished_once.get() || iv.error_shown.get() {
        return;
      }
      unsafe {
        let bar = load_ptr(&iv.progress);
        if !bar.is_null() {
          let frame: CGRect = msg_send![bar, frame];
          let nf = CGRect {
            origin: frame.origin,
            size: CGSize {
              width: 0.0,
              height: frame.size.height,
            },
          };
          let _: () = msg_send![bar, setFrame: nf];
          let _: () = msg_send![bar, setHidden: false];
        }
      }
    }

    /// 探针判定页面出错且首屏还没加载完：浮层切错误态。
    #[unsafe(method(maamShowError))]
    fn show_error(&self) {
      let iv = self.ivars();
      if iv.finished_once.get() || iv.error_shown.get() {
        return;
      }
      iv.error_shown.set(true);
      unsafe {
        let spinner = load_ptr(&iv.spinner);
        if !spinner.is_null() {
          let _: () = msg_send![spinner, stopAnimating];
          let _: () = msg_send![spinner, setHidden: true];
        }
        let label = load_ptr(&iv.overlay_label);
        if !label.is_null() {
          let text = NSString::from_str("加载失败");
          let _: () = msg_send![label, setText: &*text];
        }
        let retry = load_ptr(&iv.retry_button);
        if !retry.is_null() {
          let _: () = msg_send![retry, setHidden: false];
        }
        let bar = load_ptr(&iv.progress);
        if !bar.is_null() {
          let _: () = msg_send![bar, setHidden: true];
        }
      }
    }
  }
);

// ---------- 注册表（label -> ChromeTarget 裸指针，本模块持有所有权） ----------

fn registry() -> &'static Mutex<HashMap<String, usize>> {
  static REG: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
  REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn registry_target(label: &str) -> Option<Retained<ChromeTarget>> {
  let raw = registry().lock().unwrap().get(label).copied()?;
  unsafe { Retained::retain(raw as *mut ChromeTarget) }
}

// ---------- 安装 / 卸载 / 事件 ----------

/// 在账号窗口上安装原生装饰层。窗口刚 build 完调用（主线程语义由
/// with_webview 保证）。任何一步拿不到视图都静默放弃（窗口照常可用，
/// 只是没有装饰层）。
pub fn install(
  window: &WebviewWindow,
  mgr: &Arc<SessionManager>,
  app: &AppHandle,
  uuid: &str,
  alias: &str,
  saved_pos: Option<(f64, f64)>,
) {
  let label = window.label().to_string();
  let mgr = mgr.clone();
  let app = app.clone();
  let uuid = uuid.to_string();
  let alias = alias.to_string();
  let _ = window.with_webview(move |pw| {
    unsafe {
      let wk = pw.inner() as *mut AnyObject;
      if wk.is_null() {
        return;
      }
      let superview: *mut AnyObject = msg_send![wk, superview];
      if superview.is_null() {
        return;
      }
      let _: () = msg_send![superview, layoutIfNeeded];
      let guide: *mut AnyObject = msg_send![superview, safeAreaLayoutGuide];
      if guide.is_null() {
        return;
      }
      let safe: CGRect = msg_send![guide, layoutFrame];
      let Some(mtm) = MainThreadMarker::new() else {
        return;
      };

      // 目标对象（注册表持有，见文件头注释）
      let ivars = ChromeIvars {
        app: app.clone(),
        mgr: mgr.clone(),
        label: label.clone(),
        uuid: uuid.clone(),
        alias: alias.clone(),
        webview: AtomicUsize::new(wk as usize),
        button: AtomicUsize::new(0),
        overlay: AtomicUsize::new(0),
        spinner: AtomicUsize::new(0),
        overlay_label: AtomicUsize::new(0),
        retry_button: AtomicUsize::new(0),
        progress: AtomicUsize::new(0),
        drag_origin: std::cell::Cell::new((0.0, 0.0)),
        drag_moved: std::cell::Cell::new(false),
        last_drag_end: std::cell::Cell::new(None),
        finished_once: std::cell::Cell::new(false),
        error_shown: std::cell::Cell::new(false),
      };
      let partial = ChromeTarget::alloc(mtm).set_ivars(ivars);
      let target: Retained<ChromeTarget> = msg_send![super(partial), init];
      let target_ptr = &*target as *const ChromeTarget as *mut AnyObject;
      let iv = target.ivars();

      // alloc/init 出来的视图都是 +1 持有：addSubview 后 superview 会
      // 再保留一份，这里随即 release 掉自己这份，生命周期归视图层级。

      // 加载浮层（盖住安全区 = 网页视口）
      let overlay: *mut AnyObject = msg_send![class!(UIView), alloc];
      let overlay: *mut AnyObject = msg_send![overlay, initWithFrame: safe];
      let bg: *mut AnyObject = msg_send![class!(UIColor), systemBackgroundColor];
      let _: () = msg_send![overlay, setBackgroundColor: bg];
      let _: () = msg_send![overlay, setAutoresizingMask: 18usize];
      let _: () = msg_send![superview, addSubview: overlay];
      let _: () = msg_send![overlay, release];
      iv.overlay.store(overlay as usize, Ordering::SeqCst);

      // 转圈
      let spinner: *mut AnyObject = msg_send![class!(UIActivityIndicatorView), alloc];
      let spinner: *mut AnyObject =
        msg_send![spinner, initWithActivityIndicatorStyle: 4isize];
      let spin_frame = CGRect {
        origin: CGPoint {
          x: (safe.size.width - 40.0) / 2.0,
          y: safe.size.height / 2.0 - 64.0,
        },
        size: CGSize {
          width: 40.0,
          height: 40.0,
        },
      };
      let _: () = msg_send![spinner, setFrame: spin_frame];
      let spin_color: *mut AnyObject = msg_send![class!(UIColor), secondaryLabelColor];
      let _: () = msg_send![spinner, setColor: spin_color];
      let _: () = msg_send![spinner, setUserInteractionEnabled: false];
      let _: () = msg_send![spinner, setAutoresizingMask: 45usize];
      let _: () = msg_send![spinner, startAnimating];
      let _: () = msg_send![overlay, addSubview: spinner];
      let _: () = msg_send![spinner, release];
      iv.spinner.store(spinner as usize, Ordering::SeqCst);

      // 别名标签
      let name_label: *mut AnyObject = msg_send![class!(UILabel), alloc];
      let name_frame = CGRect {
        origin: CGPoint {
          x: 16.0,
          y: safe.size.height / 2.0 - 12.0,
        },
        size: CGSize {
          width: (safe.size.width - 32.0).max(0.0),
          height: 24.0,
        },
      };
      let name_label: *mut AnyObject = msg_send![name_label, initWithFrame: name_frame];
      let alias_ns = NSString::from_str(&alias);
      let _: () = msg_send![name_label, setText: &*alias_ns];
      let _: () = msg_send![name_label, setTextAlignment: 1isize];
      let font: *mut AnyObject = msg_send![class!(UIFont), systemFontOfSize: 15.0f64];
      let _: () = msg_send![name_label, setFont: font];
      let label_color: *mut AnyObject = msg_send![class!(UIColor), labelColor];
      let _: () = msg_send![name_label, setTextColor: label_color];
      let _: () = msg_send![name_label, setAutoresizingMask: 45usize];
      let _: () = msg_send![overlay, addSubview: name_label];
      let _: () = msg_send![name_label, release];
      iv.overlay_label.store(name_label as usize, Ordering::SeqCst);

      // 重试按钮（默认隐藏；buttonWithType 是便利构造 +0，不 release）
      let retry: *mut AnyObject = msg_send![class!(UIButton), buttonWithType: 1isize];
      let retry_frame = CGRect {
        origin: CGPoint {
          x: (safe.size.width - 88.0) / 2.0,
          y: safe.size.height / 2.0 + 28.0,
        },
        size: CGSize {
          width: 88.0,
          height: 36.0,
        },
      };
      let _: () = msg_send![retry, setFrame: retry_frame];
      let retry_text = NSString::from_str("重试");
      let _: () = msg_send![retry, setTitle: &*retry_text, forState: 0usize];
      let _: () = msg_send![retry, setHidden: true];
      let _: () = msg_send![
        retry,
        addTarget: target_ptr,
        action: sel!(handleRetryTap:),
        forControlEvents: 64usize
      ];
      let _: () = msg_send![overlay, addSubview: retry];
      iv.retry_button.store(retry as usize, Ordering::SeqCst);

      // 返回按钮（原生悬浮，可拖动；便利构造 +0）
      let button: *mut AnyObject = msg_send![class!(UIButton), buttonWithType: 0isize];
      let btn_w = 124.0f64;
      let btn_h = 40.0f64;
      let (bx, by) = match saved_pos {
        Some((x, y)) => (
          x.clamp(safe.origin.x, (safe.max_x() - btn_w).max(safe.origin.x)),
          y.clamp(safe.origin.y, (safe.max_y() - btn_h).max(safe.origin.y)),
        ),
        None => (safe.origin.x + 10.0, safe.max_y() - btn_h - 14.0),
      };
      let btn_frame = CGRect {
        origin: CGPoint { x: bx, y: by },
        size: CGSize {
          width: btn_w,
          height: btn_h,
        },
      };
      let _: () = msg_send![button, setFrame: btn_frame];
      let btn_title = NSString::from_str("‹ 账号列表");
      let _: () = msg_send![button, setTitle: &*btn_title, forState: 0usize];
      let white: *mut AnyObject = msg_send![class!(UIColor), whiteColor];
      let _: () = msg_send![button, setTitleColor: white, forState: 0usize];
      let btn_font: *mut AnyObject =
        msg_send![class!(UIFont), systemFontOfSize: 14.0f64, weight: 0.3f64];
      let title_label: *mut AnyObject = msg_send![button, titleLabel];
      if !title_label.is_null() {
        let _: () = msg_send![title_label, setFont: btn_font];
      }
      let btn_bg: *mut AnyObject =
        msg_send![class!(UIColor), colorWithWhite: 0.11f64, alpha: 0.85f64];
      let _: () = msg_send![button, setBackgroundColor: btn_bg];
      let layer: *mut AnyObject = msg_send![button, layer];
      if !layer.is_null() {
        let _: () = msg_send![layer, setCornerRadius: 20.0f64];
        let _: () = msg_send![layer, setBorderWidth: 1.0f64];
        let border: *mut AnyObject =
          msg_send![class!(UIColor), colorWithWhite: 1.0f64, alpha: 0.25f64];
        let cg: *mut c_void = msg_send![border, CGColor];
        let _: () = msg_send![layer, setBorderColor: cg];
      }
      let _: () = msg_send![
        button,
        addTarget: target_ptr,
        action: sel!(handleBackTap:),
        forControlEvents: 64usize
      ];
      let pan: *mut AnyObject = msg_send![class!(UIPanGestureRecognizer), alloc];
      let pan: *mut AnyObject =
        msg_send![pan, initWithTarget: target_ptr, action: sel!(handlePan:)];
      // cancelsTouchesInView 必须关：默认开时，轻点只要带一点滑动
      // 就会触发 pan 识别并取消按钮的 touch，TouchUpInside 不再
      // 送达，表现为返回按钮「有时候点不动」。关掉后拖动结束的
      // TouchUpInside 由 handleBackTap 的 350ms 吞点击兜底。
      let _: () = msg_send![pan, setCancelsTouchesInView: false];
      let _: () = msg_send![button, addGestureRecognizer: pan];
      let _: () = msg_send![pan, release];
      let _: () = msg_send![button, setAutoresizingMask: 45usize];
      let _: () = msg_send![superview, addSubview: button];
      iv.button.store(button as usize, Ordering::SeqCst);

      // 顶部进度条（最后加 = 最上层）
      let bar: *mut AnyObject = msg_send![class!(UIView), alloc];
      let bar_frame = CGRect {
        origin: CGPoint {
          x: safe.origin.x,
          y: safe.origin.y,
        },
        size: CGSize {
          width: 0.0,
          height: 2.5,
        },
      };
      let bar: *mut AnyObject = msg_send![bar, initWithFrame: bar_frame];
      let bar_color: *mut AnyObject = msg_send![class!(UIColor), systemBlueColor];
      let _: () = msg_send![bar, setBackgroundColor: bar_color];
      let _: () = msg_send![bar, setUserInteractionEnabled: false];
      let _: () = msg_send![bar, setAutoresizingMask: 2usize];
      let _: () = msg_send![superview, addSubview: bar];
      let _: () = msg_send![bar, release];
      iv.progress.store(bar as usize, Ordering::SeqCst);

      // KVO 进度监听
      let key_path = NSString::from_str("estimatedProgress");
      let _: () = msg_send![
        wk,
        addObserver: target_ptr,
        forKeyPath: &*key_path,
        options: 0usize,
        context: std::ptr::null_mut::<c_void>()
      ];

      // 注册表接管 target 所有权
      let raw = Retained::into_raw(target) as usize;
      registry().lock().unwrap().insert(label.clone(), raw);
    }
  });
}

/// 关窗前调用：摘 KVO、摘视图、释放 target。窗口已不存在时只释放 target。
pub fn uninstall(app: &AppHandle, label: &str) {
  let raw = registry().lock().unwrap().remove(label);
  let Some(raw) = raw else {
    return;
  };
  if let Some(win) = app.get_webview_window(label) {
    // with_webview 异步派发到主线程：target 必须在闭包里摘完
    // KVO 和视图之后再释放，不能派发完就在调用线程释放（闭包
    // 随后解引用的是已释放对象）。闭包若因窗口已销毁没被执行，
    // target 泄漏一份——比 use-after-free 安全。
    let _ = win.with_webview(move |pw| {
      unsafe {
        let target_ptr = raw as *mut AnyObject;
        let wk = pw.inner() as *mut AnyObject;
        if !wk.is_null() {
          let key_path = NSString::from_str("estimatedProgress");
          let _: () = msg_send![wk, removeObserver: target_ptr, forKeyPath: &*key_path];
        }
        let target = &*(target_ptr as *const ChromeTarget);
        let iv = target.ivars();
        for v in [
          load_ptr(&iv.button),
          load_ptr(&iv.overlay),
          load_ptr(&iv.progress),
        ] {
          if !v.is_null() {
            let _: () = msg_send![v, removeFromSuperview];
          }
        }
        let _ = Retained::from_raw(raw as *mut ChromeTarget);
      }
    });
  } else {
    unsafe {
      let _ = Retained::from_raw(raw as *mut ChromeTarget);
    }
  }
}

/// 页面加载事件（Started/Finished）转发给 target。
/// 经 with_webview 派发回主线程执行（target 是 MainThreadOnly）。
pub fn page_load_event(window: &WebviewWindow, finished: bool) {
  let label = window.label().to_string();
  let _ = window.with_webview(move |_| {
    let Some(target) = registry_target(&label) else {
      return;
    };
    unsafe {
      if finished {
        let _: () = msg_send![&*target, maamPageFinished];
      } else {
        let _: () = msg_send![&*target, maamPageStarted];
      }
    }
  });
}

/// 探针判定页面出错时调用：首屏未完成则浮层切错误态。同样经
/// with_webview 回主线程（探针跑在 tokio 线程上）。
pub fn show_error(window: &WebviewWindow) {
  let label = window.label().to_string();
  let _ = window.with_webview(move |_| {
    let Some(target) = registry_target(&label) else {
      return;
    };
    unsafe {
      let _: () = msg_send![&*target, maamShowError];
    }
  });
}
