//! Finder supplies the destination to the promise writer on a background operation queue.
use super::DropRequest;
use crate::operations::Result;
use block2::DynBlock;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_app_kit::{
    NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource,
    NSEvent, NSEventType, NSFilePromiseProvider, NSFilePromiseProviderDelegate, NSImage, NSView,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSOperationQueue, NSPoint, NSProcessInfo, NSRect, NSSize,
    NSString, NSURL, ns_string,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::mpsc::{self, Sender};

struct Promise {
    name: Retained<NSString>,
    requests: Sender<DropRequest>,
    queue: Retained<NSOperationQueue>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[name = "OrbisFilePromiseWriter"]
    #[ivars = Promise]
    struct Writer;

    unsafe impl NSObjectProtocol for Writer {}

    unsafe impl NSFilePromiseProviderDelegate for Writer {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn filename(&self, _: &NSFilePromiseProvider, _: &NSString) -> Retained<NSString> {
            self.ivars().name.clone()
        }

        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn queue(&self, _: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            self.ivars().queue.clone()
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write(
            &self,
            _: &NSFilePromiseProvider,
            url: &NSURL,
            complete: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let error = self.fulfill(url).err().map(|message| {
                let description = NSString::from_str(&message);
                let info = NSDictionary::<NSString, AnyObject>::from_slices(
                    &[NSError::NSLocalizedDescriptionKey()],
                    &[&description],
                );
                // The localized description key takes an NSString.
                unsafe {
                    NSError::errorWithDomain_code_userInfo(ns_string!("Orbis"), 1, Some(&info))
                }
            });
            let pointer = error
                .as_ref()
                .map_or(std::ptr::null_mut(), |e| Retained::as_ptr(e).cast_mut());
            complete.call((pointer,));
        }
    }
);

impl Writer {
    fn new(name: &str, requests: Sender<DropRequest>) -> Retained<Self> {
        let writer = Self::alloc().set_ivars(Promise {
            name: NSString::from_str(name),
            requests,
            queue: NSOperationQueue::new(),
        });
        // NSObject initialization after initializing the Rust ivars.
        unsafe { msg_send![super(writer), init] }
    }

    fn provider(&self, directory: bool) -> Retained<NSFilePromiseProvider> {
        let file_type = if directory {
            ns_string!("public.folder")
        } else {
            ns_string!("public.data")
        };
        NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            file_type,
            ProtocolObject::from_ref(self),
        )
    }

    fn cancel(&self) {
        let _ = self.ivars().requests.send(None);
    }

    fn fulfill(&self, url: &NSURL) -> std::result::Result<(), String> {
        let Some(path) = url.isFileURL().then(|| url.to_file_path()).flatten() else {
            self.cancel();
            return Err("Finder supplied an invalid drop destination.".into());
        };
        let (reply, result) = mpsc::channel();
        self.ivars()
            .requests
            .send(Some((path, reply)))
            .map_err(|_| "The drag was cancelled.")?;
        result
            .recv()
            .map_err(|_| "Extraction stopped before completing the drop.")?
    }
}

// AppKit calls the drag source on the main thread. The promise writer can outlive the
// gesture and receives its write callback on its own operation queue.
define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "OrbisDraggingSource"]
    #[ivars = Retained<Writer>]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
            if context == NSDraggingContext::OutsideApplication { NSDragOperation::Copy } else { NSDragOperation::empty() }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _: &NSDraggingSession, _: NSPoint, operation: NSDragOperation) {
            if operation.is_empty() {
                self.ivars().cancel();
            }
        }
    }
);

impl DragSource {
    fn offer(
        mtm: MainThreadMarker,
        writer: Retained<Writer>,
        directory: bool,
    ) -> (Retained<Self>, Retained<NSFilePromiseProvider>) {
        let provider = writer.provider(directory);
        let source = Self::alloc(mtm).set_ivars(writer);
        // NSObject initialization after initializing the Rust ivars.
        let source: Retained<Self> = unsafe { msg_send![super(source), init] };
        // AppKit holds the promise delegate weakly. The provider retains the source and
        // its writer until Finder releases the promise, even after the gesture ends.
        unsafe { provider.setUserInfo(Some(&source)) };
        (source, provider)
    }
}

pub(super) fn begin(
    frame: &eframe::Frame,
    name: &str,
    directory: bool,
    requests: Sender<DropRequest>,
) -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or("A Finder drag must start on the main thread.")?;
    let RawWindowHandle::AppKit(handle) = frame.window_handle()?.as_raw() else {
        return Err("Finder dragging requires an AppKit window".into());
    };
    // eframe owns this NSView throughout this main-thread call.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    let window = view.window().ok_or("The source view has no window.")?;
    if NSEvent::pressedMouseButtons() & 1 == 0 {
        return Err("Drag the item with the primary mouse button held down.".into());
    }
    let location = window.mouseLocationOutsideOfEventStream();
    // egui can start the drag during a redraw, when AppKit's current event is no longer the drag.
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDragged, location, NSEvent::modifierFlags_class(),
        NSProcessInfo::processInfo().systemUptime(), window.windowNumber(), None, 0, 1, 1.0,
    ).ok_or("Could not create a drag event.")?;

    let writer = Writer::new(name, requests);
    let symbol = if directory {
        ns_string!("folder")
    } else {
        ns_string!("doc")
    };
    let icon = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        symbol,
        Some(&writer.ivars().name),
    );
    let (source, provider) = DragSource::offer(mtm, writer, directory);
    let item = NSDraggingItem::initWithPasteboardWriter(
        NSDraggingItem::alloc(),
        ProtocolObject::from_ref(&*provider),
    );
    let point = view.convertPoint_fromView(location, None);
    let frame = NSRect::new(
        NSPoint::new(point.x - 12.0, point.y - 12.0),
        NSSize::new(24.0, 24.0),
    );
    // AppKit accepts an NSImage as the contents.
    unsafe { item.setDraggingFrame_contents(frame, icon.as_deref().map(|image| image.as_ref())) };
    let items = NSArray::from_retained_slice(&[item]);
    let source = ProtocolObject::<dyn NSDraggingSource>::from_ref(&*source);
    // AppKit documents nil on failure. The generated NSView binding requires a non-null return.
    // The receiver and arguments match the native declaration.
    require_drag_session(unsafe {
        msg_send![view, beginDraggingSessionWithItems: &*items, event: &*event, source: source]
    })
}

fn require_drag_session(session: Option<Retained<NSDraggingSession>>) -> Result<()> {
    session
        .map(drop)
        .ok_or_else(|| "Finder could not start the drag session.".into())
}

#[test]
fn rejected_session_reports_a_drag_error() {
    assert_eq!(
        require_drag_session(None).unwrap_err().to_string(),
        "Finder could not start the drag session."
    );
}

// Invoke the provider through Objective-C dispatch, as Finder does.
#[cfg(test)]
pub(super) fn write_test_promise(
    name: &str,
    directory: bool,
    sender: Sender<DropRequest>,
    path: &std::path::Path,
) -> std::result::Result<(), String> {
    let writer = Writer::new(name, sender);
    let provider = writer.provider(directory);
    let (called, completion) = mpsc::channel();
    let complete = block2::StackBlock::new(move |error: *mut NSError| {
        // The delegate keeps the optional error alive for this callback.
        let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        called.send(error.map_or(Ok(()), Err)).unwrap();
    });
    provider
        .delegate()
        .unwrap()
        .filePromiseProvider_writePromiseToURL_completionHandler(
            &provider,
            &NSURL::from_file_path(path).unwrap(),
            &complete,
        );
    completion.try_recv().expect("file promise completion")
}
