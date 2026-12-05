//! iOS 通知委托：给 UNUserNotificationCenter 挂上
//! UNUserNotificationCenterDelegate，补齐 iOS 的通知机制。
//!
//! 背景：iOS 上 App 在前台时，UN 通知默认不弹横幅、不响声音，
//! 只静默进通知中心——必须有委托在 willPresent 里显式返回
//! Banner | Sound | List 才与后台时一致。macOS 当年遇到同样的
//! 「投递成功却没动静」时绕道走了旧式 NSUserNotificationCenter，
//! 但 iOS 没有旧通道，委托就是 iOS 的正解。审批提醒恰恰大多发生
//! 在用户正用着 App（另一个账号窗口）的时候，这块缺失最伤。
//!
//! center.delegate 是弱引用，委托对象须与进程同寿：install 后
//! 故意泄漏（进程级单例，与 macOS NWPathMonitor 的处理一致）。

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, ClassType, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{NSObject, NSObjectProtocol};
use objc2_user_notifications::{
  UNNotification, UNNotificationPresentationOptions, UNUserNotificationCenter,
  UNUserNotificationCenterDelegate,
};

define_class!(
  #[unsafe(super(NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "MaamNotificationDelegate"]
  pub struct NotificationDelegate;

  unsafe impl NSObjectProtocol for NotificationDelegate {}

  unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
    #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
    fn userNotificationCenter_willPresentNotification_withCompletionHandler(
      &self,
      _center: &UNUserNotificationCenter,
      _notification: &UNNotification,
      completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
    ) {
      // 前台也按横幅 + 声音 + 列表呈现，与后台投递一致。
      completion_handler.call((
        UNNotificationPresentationOptions::Banner
          | UNNotificationPresentationOptions::Sound
          | UNNotificationPresentationOptions::List,
      ));
    }
  }
);

/// App 启动（setup，主线程）时调用一次。
pub fn install_delegate() {
  let Some(mtm) = MainThreadMarker::new() else {
    return;
  };
  let partial = NotificationDelegate::alloc(mtm).set_ivars(());
  let delegate: Retained<NotificationDelegate> = unsafe { msg_send![super(partial), init] };
  let center = UNUserNotificationCenter::currentNotificationCenter();
  center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
  // 弱引用委托：对象必须活到进程结束，故意不释放。
  std::mem::forget(delegate);
}
