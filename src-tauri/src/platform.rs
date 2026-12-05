use std::path::Path;
use uuid::Uuid;

pub fn current_platform_name() -> &'static str {
  #[cfg(target_os = "ios")]
  {
    "ios"
  }
  #[cfg(not(target_os = "ios"))]
  {
    "macos"
  }
}

pub fn open_external_browser(url: &str) -> Result<(), String> {
  open::that_detached(url).map_err(|e| format!("打开系统浏览器失败: {e}"))
}

#[cfg(target_os = "ios")]
pub fn verify_desktop_profile_binding(
  _webview: &tauri::Webview,
  _expected_uuid: Uuid,
  _expected_dir: &Path,
) -> impl std::future::Future<Output = Result<(), String>> + Send {
  // iOS 上 WKWebView 类型绑定不可用；数据仓标识由构建参数直接指定，跳过二次核对。
  async move { Ok(()) }
}

#[cfg(not(target_os = "ios"))]
pub fn verify_desktop_profile_binding(
  webview: &tauri::Webview,
  expected_uuid: Uuid,
  expected_dir: &Path,
) -> impl std::future::Future<Output = Result<(), String>> + Send {
  let _ = expected_dir;
  let (tx, rx) = tokio::sync::oneshot::channel();
  let res = webview.with_webview(move |platform_wv| unsafe {
    let wk: &objc2_web_kit::WKWebView = &*platform_wv.inner().cast();
    let store = wk.configuration().websiteDataStore();
    let check = match store.identifier() {
      Some(ns_uuid) => {
        let actual = ns_uuid.UUIDString().to_string();
        let expected = expected_uuid.hyphenated().to_string();
        if actual.eq_ignore_ascii_case(&expected) {
          Ok(())
        } else {
          Err(format!(
            "WKWebsiteDataStore 标识不匹配（期望 {expected}，实际 {actual}）"
          ))
        }
      }
      None => Err("WKWebsiteDataStore 未绑定独立 UUID（落入默认资料），已阻止加载".to_string()),
    };
    let _ = tx.send(check);
  });

  async move {
    res.map_err(|e| format!("访问 macOS WebView 失败: {e}"))?;
    rx
      .await
      .map_err(|_| "核对 macOS WKWebsiteDataStore 超时或中断".to_string())?
  }
}

pub async fn delete_desktop_profile(
  app: &tauri::AppHandle,
  app_data_dir: &Path,
  uuid_str: &str,
) -> Result<(), String> {
  let parsed = Uuid::parse_str(uuid_str).map_err(|e| format!("非法 UUID: {e}"))?;
  let _ = app_data_dir;
  let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
  let uuid_formatted = parsed.hyphenated().to_string();
  let tx_cell = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));

  app
    .run_on_main_thread(move || {
      use objc2::AnyThread;
      use objc2_foundation::{NSError, NSString, NSUUID};
      use objc2_web_kit::WKWebsiteDataStore;

      let ns_str = NSString::from_str(&uuid_formatted);
      let Some(ns_uuid) = NSUUID::initWithUUIDString(NSUUID::alloc(), &ns_str) else {
        if let Some(sender) = tx_cell.lock().unwrap().take() {
          let _ = sender.send(Err("构造 NSUUID 失败".to_string()));
        }
        return;
      };

      let Some(mtm) = objc2::MainThreadMarker::new() else {
        if let Some(sender) = tx_cell.lock().unwrap().take() {
          let _ = sender.send(Err("当前不在 macOS 主线程".to_string()));
        }
        return;
      };

      let tx_inner = tx_cell.clone();
      let block = block2::RcBlock::new(move |err: *mut NSError| {
        let outcome = if err.is_null() {
          Ok(())
        } else {
          let msg = unsafe { (&*err).localizedDescription().to_string() };
          if msg.to_ascii_lowercase().contains("not exist")
            || msg.to_ascii_lowercase().contains("not found")
          {
            Ok(())
          } else {
            Err(format!("移除 WKWebsiteDataStore 失败: {msg}"))
          }
        };
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(outcome);
        }
      });

      unsafe {
        WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&ns_uuid, &block, mtm);
      }
    })
    .map_err(|e| format!("调度主线程清理 WKWebsiteDataStore 失败: {e}"))?;

  rx
    .await
    .map_err(|_| "等待 WKWebsiteDataStore 清理完成中断".to_string())?
}

/// 读取 macOS 系统代理设置（scutil --proxy），拼成代理 URL。
/// 优先 HTTP/HTTPS，其次 SOCKS；系统未启用代理时返回 None。
pub fn resolve_system_proxy() -> Option<String> {
  let output = std::process::Command::new("scutil")
    .arg("--proxy")
    .output()
    .ok()?;
  if !output.status.success() {
    return None;
  }
  let text = String::from_utf8_lossy(&output.stdout);
  let get = |key: &str| -> Option<String> {
    text.lines().find_map(|line| {
      let line = line.trim();
      let (k, v) = line.split_once(':')?;
      if k.trim() == key {
        Some(v.trim().to_string())
      } else {
        None
      }
    })
  };
  let enabled = |key: &str| get(key).map(|v| v == "1").unwrap_or(false);

  if enabled("HTTPEnable") || enabled("HTTPSEnable") {
    let (host, port) = if enabled("HTTPEnable") {
      (get("HTTPProxy"), get("HTTPPort"))
    } else {
      (get("HTTPSProxy"), get("HTTPSPort"))
    };
    if let (Some(host), Some(port)) = (host, port) {
      if !host.is_empty() && !port.is_empty() {
        return Some(format!("http://{host}:{port}"));
      }
    }
  }
  if enabled("SOCKSEnable") {
    if let (Some(host), Some(port)) = (get("SOCKSProxy"), get("SOCKSPort")) {
      if !host.is_empty() && !port.is_empty() {
        return Some(format!("socks5://{host}:{port}"));
      }
    }
  }
  None
}

/// 导出 / 批量导入共用的单条 Cookie。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CookieEntry {
  pub name: String,
  pub value: String,
  pub domain: String,
  #[serde(default = "default_cookie_path")]
  pub path: String,
  #[serde(default)]
  pub secure: bool,
  #[serde(default, rename = "httpOnly")]
  pub http_only: bool,
  /// 过期时间（Unix 秒）；会话 Cookie 为 None。
  #[serde(default)]
  pub expires: Option<i64>,
}

fn default_cookie_path() -> String {
  "/".to_string()
}

/// 读取某个账号 WK 数据仓里的全部 Cookie（导出用）。
pub async fn read_store_cookies(
  app: &tauri::AppHandle,
  uuid_str: &str,
) -> Result<Vec<CookieEntry>, String> {
  let parsed = Uuid::parse_str(uuid_str).map_err(|e| format!("非法 UUID: {e}"))?;
  let uuid_formatted = parsed.hyphenated().to_string();
  let (tx, rx) = tokio::sync::oneshot::channel::<Result<Vec<CookieEntry>, String>>();
  let tx_cell = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));

  app
    .run_on_main_thread(move || {
      use objc2::AnyThread;
      use objc2_foundation::{NSArray, NSHTTPCookie, NSString, NSUUID};
      use objc2_web_kit::WKWebsiteDataStore;

      let send = |v: Result<Vec<CookieEntry>, String>| {
        if let Some(sender) = tx_cell.lock().unwrap().take() {
          let _ = sender.send(v);
        }
      };
      let ns_str = NSString::from_str(&uuid_formatted);
      let Some(ns_uuid) = NSUUID::initWithUUIDString(NSUUID::alloc(), &ns_str) else {
        send(Err("构造 NSUUID 失败".to_string()));
        return;
      };
      let Some(mtm) = objc2::MainThreadMarker::new() else {
        send(Err("当前不在主线程".to_string()));
        return;
      };
      let store = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&ns_uuid, mtm) };
      let cookie_store = unsafe { store.httpCookieStore() };
      let tx_inner = tx_cell.clone();
      let block = block2::RcBlock::new(
        move |cookies: std::ptr::NonNull<NSArray<NSHTTPCookie>>| {
          let mut out: Vec<CookieEntry> = Vec::new();
          unsafe {
            for c in cookies.as_ref().iter() {
              out.push(CookieEntry {
                name: c.name().to_string(),
                value: c.value().to_string(),
                domain: c.domain().to_string(),
                path: c.path().to_string(),
                secure: c.isSecure(),
                http_only: c.isHTTPOnly(),
                expires: c.expiresDate().map(|d| d.timeIntervalSince1970() as i64),
              });
            }
          }
          if let Some(sender) = tx_inner.lock().unwrap().take() {
            let _ = sender.send(Ok(out));
          }
        },
      );
      unsafe { cookie_store.getAllCookies(&block) };
    })
    .map_err(|e| format!("调度主线程读取 Cookie 失败: {e}"))?;

  tokio::time::timeout(std::time::Duration::from_secs(6), rx)
    .await
    .map_err(|_| "读取 Cookie 超时".to_string())?
    .map_err(|_| "读取 Cookie 中断".to_string())?
}

/// 把 Cookie 原生种入某个账号的 WK 数据仓（批量导入用，走 WKHTTPCookieStore，
/// 不受 document.cookie 无法写 HttpOnly 的限制；返回实际种入条数）。
pub async fn seed_store_cookies(
  app: &tauri::AppHandle,
  uuid_str: &str,
  cookies: &[CookieEntry],
) -> Result<usize, String> {
  if cookies.is_empty() {
    return Ok(0);
  }
  let parsed = Uuid::parse_str(uuid_str).map_err(|e| format!("非法 UUID: {e}"))?;
  let uuid_formatted = parsed.hyphenated().to_string();
  let cookies = cookies.to_vec();
  let total = cookies.len();
  let (tx, rx) = tokio::sync::oneshot::channel::<Result<usize, String>>();
  let tx_cell = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));

  app
    .run_on_main_thread(move || {
      use objc2::AnyThread;
      use objc2::runtime::AnyObject;
      use objc2::rc::Retained;
      use objc2_foundation::{
        NSArray, NSDate, NSDictionary, NSHTTPCookie, NSHTTPCookieDomain, NSHTTPCookieExpires,
        NSHTTPCookieName, NSHTTPCookiePath, NSHTTPCookiePropertyKey, NSHTTPCookieSecure,
        NSHTTPCookieValue, NSString, NSUUID,
      };
      use objc2_web_kit::WKWebsiteDataStore;

      let send = |v: Result<usize, String>| {
        if let Some(sender) = tx_cell.lock().unwrap().take() {
          let _ = sender.send(v);
        }
      };
      let ns_str = NSString::from_str(&uuid_formatted);
      let Some(ns_uuid) = NSUUID::initWithUUIDString(NSUUID::alloc(), &ns_str) else {
        send(Err("构造 NSUUID 失败".to_string()));
        return;
      };
      let Some(mtm) = objc2::MainThreadMarker::new() else {
        send(Err("当前不在主线程".to_string()));
        return;
      };

      let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
      // SAFETY: 属性键是 Foundation 的常量静态字符串，只读引用。
      let (k_name, k_value, k_domain, k_path, k_secure, k_expires) = unsafe {
        (
          NSHTTPCookieName,
          NSHTTPCookieValue,
          NSHTTPCookieDomain,
          NSHTTPCookiePath,
          NSHTTPCookieSecure,
          NSHTTPCookieExpires,
        )
      };
      let mut built: Vec<Retained<NSHTTPCookie>> = Vec::new();
      for entry in &cookies {
        if entry.name.is_empty() || entry.domain.is_empty() {
          continue;
        }
        let mut keys: Vec<&NSHTTPCookiePropertyKey> = Vec::new();
        let mut vals: Vec<Retained<AnyObject>> = Vec::new();
        let mut push = |k: &'static NSHTTPCookiePropertyKey, v: Retained<AnyObject>| {
          keys.push(k);
          vals.push(v);
        };
        let as_obj = |s: &str| -> Retained<AnyObject> {
          Retained::into_super(Retained::into_super(NSString::from_str(s)))
        };
        push(k_name, as_obj(&entry.name));
        push(k_value, as_obj(&entry.value));
        push(k_domain, as_obj(&entry.domain));
        push(
          k_path,
          as_obj(if entry.path.is_empty() { "/" } else { &entry.path }),
        );
        if entry.secure {
          push(k_secure, as_obj("TRUE"));
        }
        if let Some(exp) = entry.expires {
          if exp > now_secs {
            let date = NSDate::dateWithTimeIntervalSince1970(exp as f64);
            push(
              k_expires,
              Retained::into_super(Retained::into_super(date)),
            );
          }
        }
        let dict = NSDictionary::<NSHTTPCookiePropertyKey, AnyObject>::from_retained_objects(
          &keys, &vals,
        );
        if let Some(cookie) = unsafe { NSHTTPCookie::cookieWithProperties(&dict) } {
          built.push(cookie);
        }
      }
      if built.is_empty() {
        send(Ok(0));
        return;
      }
      let built_count = built.len();
      let refs: Vec<&NSHTTPCookie> = built.iter().map(|c| &**c).collect();
      let array = NSArray::<NSHTTPCookie>::from_slice(&refs);
      let store = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&ns_uuid, mtm) };
      let cookie_store = unsafe { store.httpCookieStore() };
      let tx_inner = tx_cell.clone();
      let block = block2::RcBlock::new(move || {
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(Ok(built_count));
        }
      });
      unsafe {
        cookie_store.setCookies_completionHandler(&array, Some(&block));
      }
      let _ = total;
    })
    .map_err(|e| format!("调度主线程种入 Cookie 失败: {e}"))?;

  tokio::time::timeout(std::time::Duration::from_secs(8), rx)
    .await
    .map_err(|_| "种入 Cookie 超时".to_string())?
    .map_err(|_| "种入 Cookie 中断".to_string())?
}

/// iOS：把 WebView 约束到安全区内（避开状态栏 / 刘海 / Home 指示条）。
///
/// Tauri/wry 在 iOS 上把 WKWebView 铺满整个窗口，网页会画到状态栏和
/// Home 指示条下面，第三方页面自己改不了。这里用 Auto Layout 把
/// webview 四边钉到父视图的 safeAreaLayoutGuide，网页视口即安全区，
/// 布局与浏览器一致。用纯 objc2 运行时消息实现，不引入 objc2-ui-kit。
#[cfg(target_os = "ios")]
pub fn constrain_webview_to_safe_area(window: &tauri::WebviewWindow) {
  use objc2::msg_send;
  use objc2::runtime::AnyObject;
  let _ = window.with_webview(|platform_webview| {
    unsafe {
      let wk = platform_webview.inner() as *mut AnyObject;
      if wk.is_null() {
        return;
      }
      let superview: *mut AnyObject = msg_send![wk, superview];
      if superview.is_null() {
        return;
      }
      let guide: *mut AnyObject = msg_send![superview, safeAreaLayoutGuide];
      if guide.is_null() {
        return;
      }
      let _: () = msg_send![wk, setTranslatesAutoresizingMaskIntoConstraints: false];
      // 四边依次钉住：top / bottom / leading / trailing。
      let wv_anchor: *mut AnyObject = msg_send![wk, topAnchor];
      let g_anchor: *mut AnyObject = msg_send![guide, topAnchor];
      let c: *mut AnyObject = msg_send![wv_anchor, constraintEqualToAnchor: g_anchor];
      let _: () = msg_send![c, setActive: true];
      let wv_anchor: *mut AnyObject = msg_send![wk, bottomAnchor];
      let g_anchor: *mut AnyObject = msg_send![guide, bottomAnchor];
      let c: *mut AnyObject = msg_send![wv_anchor, constraintEqualToAnchor: g_anchor];
      let _: () = msg_send![c, setActive: true];
      let wv_anchor: *mut AnyObject = msg_send![wk, leadingAnchor];
      let g_anchor: *mut AnyObject = msg_send![guide, leadingAnchor];
      let c: *mut AnyObject = msg_send![wv_anchor, constraintEqualToAnchor: g_anchor];
      let _: () = msg_send![c, setActive: true];
      let wv_anchor: *mut AnyObject = msg_send![wk, trailingAnchor];
      let g_anchor: *mut AnyObject = msg_send![guide, trailingAnchor];
      let c: *mut AnyObject = msg_send![wv_anchor, constraintEqualToAnchor: g_anchor];
      let _: () = msg_send![c, setActive: true];
    }
  });
}
