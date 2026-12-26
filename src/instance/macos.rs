//! Single instance on macOS: LaunchServices keeps the app unique and sends it what to open,
//! as an `odoc` Apple event or through the Finder service declared in `Info.plist`.

use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, OnceLock};

use block2::RcBlock;
use crossbeam_channel::{Receiver, Sender};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, ClassType, DefinedClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationWillFinishLaunchingNotification, NSPasteboard, NSPasteboardURLReadingFileURLsOnlyKey,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSNumber,
    NSString, NSURL,
};

use super::{Claim, Forwarded};

const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
const OPEN_DOCUMENTS: u32 = u32::from_be_bytes(*b"odoc");
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

type Wake = Arc<dyn Fn() + Send + Sync>;
type ObserverToken = Retained<ProtocolObject<dyn NSObjectProtocol>>;

pub struct Primary {
    incoming: Receiver<Forwarded>,
    wake: Arc<OnceLock<Wake>>,
    /// The observer token and the object macOS calls back.
    _registration: Option<(ObserverToken, Retained<Opener>)>,
}

impl Primary {
    pub fn set_wake(&self, wake: Wake) {
        let _ = self.wake.set(wake);
    }

    /// Does nothing: macOS brings the app forward itself.
    pub fn set_target_window(&self, _hwnd: isize) {}

    pub fn try_iter(&self) -> Vec<Forwarded> {
        self.incoming.try_iter().collect()
    }
}

struct Inbox {
    tx: Sender<Forwarded>,
    wake: Arc<OnceLock<Wake>>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements and `Opener` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "ImageMozOpener"]
    #[ivars = Inbox]
    struct Opener;

    impl Opener {
        #[unsafe(method(openDocuments:reply:))]
        fn open_documents(&self, event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
            let direct: Option<Retained<NSAppleEventDescriptor>> =
                unsafe { msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT] };
            let Some(direct) = direct else {
                log::warn!("open event without a direct object: ignored");
                return;
            };
            self.deliver(&descriptor_urls(&direct));
        }

        #[unsafe(method(openFolder:userData:error:))]
        fn open_folder(&self, pasteboard: &NSPasteboard, _data: Option<&NSString>, _error: *mut *mut NSString) {
            let classes: Retained<NSArray<AnyClass>> = NSArray::from_slice(&[NSURL::class()]);
            let yes = NSNumber::new_bool(true);
            let yes: &AnyObject = &yes;
            let options = NSDictionary::from_slices(&[unsafe { NSPasteboardURLReadingFileURLsOnlyKey }], &[yes]);
            let Some(objects) = (unsafe { pasteboard.readObjectsForClasses_options(&classes, Some(&options)) }) else {
                log::warn!("service pasteboard cannot be read: ignored");
                return;
            };
            let urls: Vec<_> = objects.iter().filter_map(|object| object.downcast::<NSURL>().ok()).collect();
            self.deliver(&NSArray::from_retained_slice(&urls));
        }
    }
);

impl Opener {
    fn new(inbox: Inbox) -> Retained<Self> {
        let this = Self::alloc().set_ivars(inbox);
        unsafe { msg_send![super(this), init] }
    }

    fn deliver(&self, urls: &NSArray<NSURL>) {
        let paths = file_paths(urls);
        if paths.is_empty() {
            log::warn!("open request without a file path: ignored");
            return;
        }
        let inbox = self.ivars();
        for path in paths {
            let _ = inbox.tx.send(Some(path));
        }
        // Not set yet on a cold start: the first frame drains the channel anyway.
        if let Some(wake) = inbox.wake.get() {
            wake();
        }
    }
}

/// The URLs an event parameter names: a list of them, or a single one that is not a list.
fn descriptor_urls(direct: &NSAppleEventDescriptor) -> Retained<NSArray<NSURL>> {
    let urls: Vec<_> = match direct.numberOfItems() {
        0 => direct.fileURLValue().into_iter().collect(),
        count => (1..=count).filter_map(|i| direct.descriptorAtIndex(i)?.fileURLValue()).collect(),
    };
    NSArray::from_retained_slice(&urls)
}

/// The paths of the file URLs among `urls`; other schemes are dropped.
pub fn file_paths(urls: &NSArray<NSURL>) -> Vec<PathBuf> {
    urls.iter().filter(|url| url.isFileURL()).filter_map(|url| url.to_file_path()).collect()
}

/// A `Primary` nothing sends to yet, and the sender that feeds it.
fn channel() -> (Sender<Forwarded>, Primary) {
    let (tx, incoming) = crossbeam_channel::unbounded();
    (tx, Primary { incoming, wake: Arc::default(), _registration: None })
}

/// Listens for what macOS asks to open. The handlers go in from `willFinishLaunching`, which
/// is what lets them receive the event of a cold start too.
fn register(opener: Retained<Opener>) -> ObserverToken {
    let block = RcBlock::new(move |_: NonNull<NSNotification>| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let manager = NSAppleEventManager::sharedAppleEventManager();
        let handler: &AnyObject = &opener;
        unsafe {
            let _: () = msg_send![
                &*manager,
                setEventHandler: handler,
                andSelector: sel!(openDocuments:reply:),
                forEventClass: CORE_EVENT_CLASS,
                andEventID: OPEN_DOCUMENTS
            ];
            NSApplication::sharedApplication(mtm).setServicesProvider(Some(handler));
        }
    });
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationWillFinishLaunchingNotification),
            None,
            None,
            &block,
        )
    }
}

/// Always the primary instance: LaunchServices never starts a second one.
pub fn claim(_cli: Option<&Path>) -> Claim {
    let (tx, mut primary) = channel();
    let opener = Opener::new(Inbox { tx, wake: primary.wake.clone() });
    primary._registration = Some((register(opener.clone()), opener));
    Claim::Run(Some(primary))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2_foundation::{NSArray, NSString, NSURL};

    use super::*;

    fn file_url(path: &str) -> Retained<NSURL> {
        NSURL::fileURLWithPath(&NSString::from_str(path))
    }

    fn web_url(address: &str) -> Retained<NSURL> {
        NSURL::URLWithString(&NSString::from_str(address)).unwrap()
    }

    #[test]
    fn only_file_urls_become_paths() {
        let urls = [file_url("/tmp/dossier é/a.png"), web_url("https://example.com/a.png")];
        let paths = file_paths(&NSArray::from_retained_slice(&urls));
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].file_name().unwrap(), "a.png");
    }

    #[test]
    fn an_odoc_parameter_is_one_url_or_a_list_of_them() {
        let one = NSAppleEventDescriptor::descriptorWithFileURL(&file_url("/tmp/a"));
        assert_eq!(file_paths(&descriptor_urls(&one)), [PathBuf::from("/tmp/a")]);

        let list = NSAppleEventDescriptor::listDescriptor();
        assert!(file_paths(&descriptor_urls(&list)).is_empty());
        list.insertDescriptor_atIndex(&one, 0);
        list.insertDescriptor_atIndex(&NSAppleEventDescriptor::descriptorWithFileURL(&file_url("/tmp/b")), 0);
        assert_eq!(file_paths(&descriptor_urls(&list)), [PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]);
    }

    #[test]
    fn paths_received_before_the_ui_exists_are_kept() {
        let (tx, primary) = channel();
        let opener = Opener::new(Inbox { tx, wake: primary.wake.clone() });
        opener.deliver(&NSArray::from_retained_slice(&[file_url("/a")]));
        assert_eq!(primary.try_iter(), [Some(PathBuf::from("/a"))]);
    }
}
