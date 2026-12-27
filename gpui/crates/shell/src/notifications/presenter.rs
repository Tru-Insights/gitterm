use gitterm_core::remote::protocol::v6::AttentionNotice;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Authorization {
    Unbundled,
    Undetermined,
    Denied,
    Authorized,
}

pub(super) trait Center {
    fn authorization(&self, request: bool) -> oneshot::Receiver<Authorization>;
    fn post(&self, notice: &AttentionNotice) -> oneshot::Receiver<bool>;
}

pub(super) struct Presenter {
    center: Option<Box<dyn Center>>,
    pub(super) status: Authorization,
    enabled: bool,
}

impl Presenter {
    pub(super) fn new(center: Option<Box<dyn Center>>) -> Self {
        Self {
            status: if center.is_some() {
                Authorization::Undetermined
            } else {
                Authorization::Unbundled
            },
            center,
            enabled: false,
        }
    }

    pub(super) fn set_enabled(
        &mut self,
        enabled: bool,
    ) -> Option<oneshot::Receiver<Authorization>> {
        let request = enabled && !self.enabled;
        self.enabled = enabled;
        self.refresh(request)
    }

    pub(super) fn refresh(&self, request: bool) -> Option<oneshot::Receiver<Authorization>> {
        Some(self.center.as_ref()?.authorization(request))
    }

    pub(super) fn present(&self, notice: &AttentionNotice) -> Option<oneshot::Receiver<bool>> {
        if self.enabled && self.status == Authorization::Authorized {
            return Some(self.center.as_ref()?.post(notice));
        }
        None
    }
}

#[cfg(not(test))]
pub(super) fn system_center() -> Option<Box<dyn Center>> {
    native::NativeCenter::new().map(|center| Box::new(center) as Box<dyn Center>)
}

#[cfg(test)]
pub(super) fn system_center() -> Option<Box<dyn Center>> {
    None
}

#[cfg(not(test))]
mod native {
    use std::{ptr::NonNull, sync::Mutex};

    use block2::{DynBlock, RcBlock};
    use objc2::{
        ClassType, MainThreadMarker, define_class, msg_send,
        rc::Retained,
        runtime::{Bool, ProtocolObject},
    };
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{NSBundle, NSError, NSObject, NSObjectProtocol, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
        UNNotification, UNNotificationPresentationOptions, UNNotificationRequest,
        UNNotificationResponse, UNNotificationSettings, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    use super::*;

    define_class!(
        #[unsafe(super(NSObject))]
        struct GitTermNotificationDelegate;

        unsafe impl NSObjectProtocol for GitTermNotificationDelegate {}
        unsafe impl UNUserNotificationCenterDelegate for GitTermNotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _: &UNUserNotificationCenter,
                _: &UNNotification,
                completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                completion.call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _: &UNUserNotificationCenter,
                _: &UNNotificationResponse,
                completion: &DynBlock<dyn Fn()>,
            ) {
                dispatch2::DispatchQueue::main().exec_async(|| {
                    if let Some(main) = MainThreadMarker::new() {
                        gitterm_app_activate(main);
                    }
                });
                completion.call(());
            }
        }
    );

    fn gitterm_app_activate(main: MainThreadMarker) {
        // GPUI also uses this selector on the macOS 13 deployment target.
        #[allow(deprecated)]
        NSApplication::sharedApplication(main).activateIgnoringOtherApps(true);
    }

    pub(super) struct NativeCenter {
        center: Retained<UNUserNotificationCenter>,
        _delegate: Retained<GitTermNotificationDelegate>,
    }

    impl NativeCenter {
        pub(super) fn new() -> Option<Self> {
            NSBundle::mainBundle().bundleIdentifier()?;
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let delegate: Retained<GitTermNotificationDelegate> =
                unsafe { msg_send![GitTermNotificationDelegate::class(), new] };
            center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            Some(Self {
                center,
                _delegate: delegate,
            })
        }
    }

    impl Center for NativeCenter {
        fn authorization(&self, request: bool) -> oneshot::Receiver<Authorization> {
            let (reply, receive) = oneshot::channel();
            let reply = Mutex::new(Some(reply));
            let center = self.center.clone();
            let completion = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
                let Some(reply) = reply.lock().unwrap().take() else {
                    return;
                };
                // The settings object is valid for this callback.
                let status = unsafe { settings.as_ref() }.authorizationStatus();
                if status == UNAuthorizationStatus::NotDetermined && request {
                    let reply = Mutex::new(Some(reply));
                    let completion = RcBlock::new(move |granted: Bool, error: *mut NSError| {
                        if let Some(reply) = reply.lock().unwrap().take() {
                            let status = if !error.is_null() {
                                Authorization::Undetermined
                            } else if granted.as_bool() {
                                Authorization::Authorized
                            } else {
                                Authorization::Denied
                            };
                            _ = reply.send(status);
                        }
                    });
                    center.requestAuthorizationWithOptions_completionHandler(
                        UNAuthorizationOptions::Alert,
                        &completion,
                    );
                } else {
                    let status = match status {
                        UNAuthorizationStatus::Authorized
                        | UNAuthorizationStatus::Provisional
                        | UNAuthorizationStatus::Ephemeral => Authorization::Authorized,
                        UNAuthorizationStatus::Denied => Authorization::Denied,
                        _ => Authorization::Undetermined,
                    };
                    _ = reply.send(status);
                }
            });
            self.center
                .getNotificationSettingsWithCompletionHandler(&completion);
            receive
        }

        fn post(&self, notice: &AttentionNotice) -> oneshot::Receiver<bool> {
            let (reply, receive) = oneshot::channel();
            let reply = Mutex::new(Some(reply));
            let content = UNMutableNotificationContent::new();
            content.setTitle(&NSString::from_str(&notice.title));
            content.setBody(&NSString::from_str(&notice.body));
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                &NSString::from_str(&notice.notice_id),
                &content,
                None,
            );
            let complete = RcBlock::new(move |error: *mut NSError| {
                if let Some(reply) = reply.lock().unwrap().take() {
                    _ = reply.send(error.is_null());
                }
            });
            self.center
                .addNotificationRequest_withCompletionHandler(&request, Some(&complete));
            receive
        }
    }
}
