#[cfg(not(test))]
use block2::RcBlock;
#[cfg(not(test))]
use objc2::{
    msg_send,
    runtime::{AnyClass, Bool},
};
#[cfg(not(test))]
use objc2_foundation::NSString;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Unknown,
    Authorized,
    Denied,
    Restricted,
    Undetermined,
}

pub(super) trait Permission {
    fn status(&self) -> Access;
    fn request(&self) -> oneshot::Receiver<bool>;
}

#[cfg(not(test))]
pub(super) struct SystemPermission;

#[cfg(not(test))]
#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: &'static NSString;
}

#[cfg(not(test))]
impl Permission for SystemPermission {
    fn status(&self) -> Access {
        let Some(class) = AnyClass::get(c"AVCaptureDevice") else {
            return Access::Unknown;
        };
        // AVAuthorizationStatus is an NSInteger.
        let value: isize =
            unsafe { msg_send![class, authorizationStatusForMediaType: AVMediaTypeAudio] };
        match value {
            0 => Access::Undetermined,
            1 => Access::Restricted,
            2 => Access::Denied,
            3 => Access::Authorized,
            _ => Access::Unknown,
        }
    }

    fn request(&self) -> oneshot::Receiver<bool> {
        let (send, reply) = oneshot::channel();
        let Some(class) = AnyClass::get(c"AVCaptureDevice") else {
            let _ = send.send(false);
            return reply;
        };
        let send = std::sync::Mutex::new(Some(send));
        let answer = RcBlock::new(move |granted: Bool| {
            if let Some(send) = send.lock().unwrap().take() {
                let _ = send.send(granted.as_bool());
            }
        });
        // AVFoundation retains the completion block and may answer on another queue.
        unsafe {
            let _: () = msg_send![
                class,
                requestAccessForMediaType: AVMediaTypeAudio,
                completionHandler: &*answer
            ];
        }
        reply
    }
}

#[cfg(test)]
pub(super) struct FixturePermission;

#[cfg(test)]
impl Permission for FixturePermission {
    fn status(&self) -> Access {
        Access::Denied
    }

    fn request(&self) -> oneshot::Receiver<bool> {
        panic!("tests must inject microphone permission");
    }
}
