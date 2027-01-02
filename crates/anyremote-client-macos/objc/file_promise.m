#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef bool (*anyremote_file_promise_fetch_cb)(
    void *ctx,
    uint64_t generation,
    uint32_t entry_index,
    const char *dest_path_utf8
);

typedef void (*anyremote_file_promise_release_cb)(void *ctx);

@interface AnyRemoteClientPromiseBatch : NSObject
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) anyremote_file_promise_fetch_cb fetchCb;
@property (nonatomic, assign) anyremote_file_promise_release_cb releaseCb;
@end

@implementation AnyRemoteClientPromiseBatch
- (void)dealloc {
    if (self.ctx != NULL && self.releaseCb != NULL) {
        self.releaseCb(self.ctx);
        self.ctx = NULL;
    }
}
@end

@interface AnyRemoteClientPromiseDelegate : NSObject <NSFilePromiseProviderDelegate>
@property (nonatomic, strong) AnyRemoteClientPromiseBatch *batch;
@property (nonatomic, assign) uint64_t generation;
@property (nonatomic, assign) uint32_t entryIndex;
@property (nonatomic, copy) NSString *fileName;
@end

@implementation AnyRemoteClientPromiseDelegate

+ (NSOperationQueue *)sharedQueue {
    static NSOperationQueue *queue = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        queue = [[NSOperationQueue alloc] init];
        queue.name = @"dev.anyremote.client.filePromiseQueue";
        queue.maxConcurrentOperationCount = 2;
    });
    return queue;
}

- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)filePromiseProvider
                  fileNameForType:(NSString *)fileType {
    (void)filePromiseProvider;
    (void)fileType;
    return self.fileName ?: @"remote-file";
}

- (NSOperationQueue *)operationQueueForFilePromiseProvider:(NSFilePromiseProvider *)filePromiseProvider {
    (void)filePromiseProvider;
    return [AnyRemoteClientPromiseDelegate sharedQueue];
}

- (void)filePromiseProvider:(NSFilePromiseProvider *)filePromiseProvider
          writePromiseToURL:(NSURL *)url
          completionHandler:(void (^)(NSError * _Nullable))completionHandler {
    (void)filePromiseProvider;
    const char *destPath = url.path.UTF8String;
    if (destPath == NULL || self.batch == nil || self.batch.fetchCb == NULL) {
        NSError *err = [NSError errorWithDomain:@"dev.anyremote.clipboard"
                                           code:-1
                                       userInfo:@{ NSLocalizedDescriptionKey: @"Invalid file promise target" }];
        completionHandler(err);
        return;
    }
    BOOL ok = self.batch.fetchCb(self.batch.ctx, self.generation, self.entryIndex, destPath);
    if (ok) {
        completionHandler(nil);
    } else {
        NSError *err = [NSError errorWithDomain:@"dev.anyremote.clipboard"
                                           code:-2
                                       userInfo:@{ NSLocalizedDescriptionKey: @"Remote ARC1 file transfer failed" }];
        completionHandler(err);
    }
}

@end

// Strongly retain the currently active delegates because `NSFilePromiseProvider.delegate` is weak.
static NSArray<AnyRemoteClientPromiseDelegate *> *gClientActivePromiseDelegates = nil;

static NSString *utiForFileName(NSString *name) {
    NSString *ext = name.pathExtension;
    if (ext.length > 0) {
        if (@available(macOS 11.0, *)) {
            UTType *ut = [UTType typeWithFilenameExtension:ext];
            if (ut != nil && ut.identifier.length > 0) {
                return ut.identifier;
            }
        }
    }
    return @"public.data";
}

/// Registers lazy `NSFilePromiseProvider` entries on `[NSPasteboard generalPasteboard]`.
/// Returns the resulting pasteboard `changeCount` on success, or `-1` on failure.
intptr_t anyremote_client_write_file_promises(
    uint64_t generation,
    const char *const *names_utf8,
    const uint32_t *entry_indices,
    size_t count,
    void *ctx,
    anyremote_file_promise_fetch_cb fetch_cb,
    anyremote_file_promise_release_cb release_cb
) {
    if (names_utf8 == NULL || entry_indices == NULL || count == 0 || fetch_cb == NULL) {
        if (ctx != NULL && release_cb != NULL) {
            release_cb(ctx);
        }
        return -1;
    }
    @autoreleasepool {
        AnyRemoteClientPromiseBatch *batch = [[AnyRemoteClientPromiseBatch alloc] init];
        batch.ctx = ctx;
        batch.fetchCb = fetch_cb;
        batch.releaseCb = release_cb;

        NSMutableArray<NSFilePromiseProvider *> *providers = [NSMutableArray arrayWithCapacity:count];
        NSMutableArray<AnyRemoteClientPromiseDelegate *> *delegates = [NSMutableArray arrayWithCapacity:count];

        for (size_t i = 0; i < count; i++) {
            if (names_utf8[i] == NULL) {
                continue;
            }
            NSString *name = [NSString stringWithUTF8String:names_utf8[i]];
            if (name == nil || name.length == 0) {
                continue;
            }
            AnyRemoteClientPromiseDelegate *del = [[AnyRemoteClientPromiseDelegate alloc] init];
            del.batch = batch;
            del.generation = generation;
            del.entryIndex = entry_indices[i];
            del.fileName = name;

            NSFilePromiseProvider *provider =
                [[NSFilePromiseProvider alloc] initWithFileType:utiForFileName(name) delegate:del];
            [delegates addObject:del];
            [providers addObject:provider];
        }

        if (providers.count == 0) {
            return -1;
        }

        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (pb == nil) {
            return -1;
        }
        [pb clearContents];
        BOOL ok = [pb writeObjects:providers];
        if (!ok) {
            return -1;
        }
        gClientActivePromiseDelegates = [delegates copy];
        return (intptr_t)[pb changeCount];
    }
}
