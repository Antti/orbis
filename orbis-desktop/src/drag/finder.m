#import <AppKit/AppKit.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

extern char *orbis_drag_write(void *sender, const char *path);
extern void orbis_drag_free_error(char *message);
extern void orbis_drag_cancel(void *sender);
extern void orbis_drag_release(void *sender);

@interface OrbisFilePromise : NSObject <NSFilePromiseProviderDelegate, NSDraggingSource>
@property(nonatomic) void *sender;
@property(nonatomic, copy) NSString *name;
@property(nonatomic, strong) NSOperationQueue *queue;
@end

@implementation OrbisFilePromise
- (void)dealloc {
    orbis_drag_release(_sender);
}
- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)provider fileNameForType:(NSString *)type {
    return self.name;
}
- (NSOperationQueue *)operationQueueForFilePromiseProvider:(NSFilePromiseProvider *)provider {
    return self.queue;
}
- (void)filePromiseProvider:(NSFilePromiseProvider *)provider writePromiseToURL:(NSURL *)url
          completionHandler:(void (^)(NSError *))complete {
    const char *path = url.fileSystemRepresentation;
    NSError *error = nil;
    if (!url.isFileURL || !path) {
        orbis_drag_cancel(self.sender);
        error = [NSError errorWithDomain:NSCocoaErrorDomain code:NSFileWriteInvalidFileNameError userInfo:nil];
    } else {
        char *message = orbis_drag_write(self.sender, path);
        if (message) {
            error = [NSError errorWithDomain:@"Orbis" code:1
                                    userInfo:@{NSLocalizedDescriptionKey: @(message)}];
            orbis_drag_free_error(message);
        }
    }
    complete(error);
}
- (NSDragOperation)draggingSession:(NSDraggingSession *)session
    sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    return context == NSDraggingContextOutsideApplication ? NSDragOperationCopy : NSDragOperationNone;
}
- (void)draggingSession:(NSDraggingSession *)session endedAtPoint:(NSPoint)point operation:(NSDragOperation)operation {
    if (operation == NSDragOperationNone) {
        orbis_drag_cancel(self.sender);
    }
}
@end

bool orbis_begin_file_drag(void *viewPtr, const char *name, bool directory, void *sender) {
    OrbisFilePromise *delegate = [OrbisFilePromise new];
    delegate.sender = sender;
    NSView *view = (__bridge NSView *)viewPtr;
    NSWindow *window = view.window;
    if (!window || !(NSEvent.pressedMouseButtons & 1)) return false;
    delegate.name = @(name);
    delegate.queue = [NSOperationQueue new];
    NSFilePromiseProvider *provider = [[NSFilePromiseProvider alloc]
        initWithFileType:(directory ? @"public.folder" : @"public.data") delegate:delegate];
    // AppKit's delegate property is weak. Keep it alive with the pasteboard writer,
    // including the interval between the end of the drag and the promised write.
    provider.userInfo = delegate;
    NSDraggingItem *item = [[NSDraggingItem alloc] initWithPasteboardWriter:provider];
    NSPoint location = window.mouseLocationOutsideOfEventStream;
    NSPoint point = [view convertPoint:location fromView:nil];
    NSImage *image = [NSImage imageWithSystemSymbolName:directory ? @"folder" : @"doc"
                                accessibilityDescription:delegate.name];
    [item setDraggingFrame:NSMakeRect(point.x - 12, point.y - 12, 24, 24) contents:image];
    // egui renders between AppKit events, so currentEvent can be a redraw event.
    NSEvent *event = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDragged location:location
        modifierFlags:NSEvent.modifierFlags timestamp:NSProcessInfo.processInfo.systemUptime
        windowNumber:window.windowNumber context:nil eventNumber:0 clickCount:1 pressure:1];
    return [view beginDraggingSessionWithItems:@[item] event:event source:delegate] != nil;
}

char *orbis_move_item(const char *source, const char *destination) {
    @autoreleasepool {
        NSFileManager *manager = NSFileManager.defaultManager;
        NSURL *from = [NSURL fileURLWithFileSystemRepresentation:source isDirectory:NO relativeToURL:nil];
        NSURL *to = [NSURL fileURLWithFileSystemRepresentation:destination isDirectory:NO relativeToURL:nil];
        NSError *error = nil;
        if ([manager moveItemAtURL:from toURL:to error:&error]) return NULL;
        return strdup(error.localizedDescription.UTF8String ?: "Could not move the extracted item.");
    }
}
void orbis_free_message(char *message) { free(message); }
