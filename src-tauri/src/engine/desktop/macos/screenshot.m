#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <errno.h>
#include <os/lock.h>
#include <stdint.h>
#include <stdlib.h>

// Keep in sync with Screenshot in screen.rs.
typedef struct {
    uint32_t display;
    uint32_t width;
    uint32_t height;
    CGImageRef image;
} DDScreenshot;

// Callbacks may outlive the deadline. They own the batch, never the caller's
// array. The lock protects completion state and ownership of the images.
@interface DDCaptureBatch : NSObject {
    @public
    DDScreenshot *_screens;
    @private
    DDScreenshot _single;
    os_unfair_lock _lock;
    dispatch_semaphore_t _done;
    dispatch_time_t _deadline;
    size_t _pending;
    int64_t _status;
    uint32_t _failedDisplay;
}
- (instancetype)initWithScreens:(const DDScreenshot *)screens
                         count:(size_t)count
                      deadline:(dispatch_time_t)deadline;
- (BOOL)canSubmit;
- (void)fail:(int64_t)status display:(uint32_t)display;
- (void)complete:(size_t)index image:(CGImageRef)image error:(NSError *)error;
- (int64_t)takeImages:(DDScreenshot *)screens count:(size_t)count failure:(uint32_t *)failure;
@end

@implementation DDCaptureBatch
- (instancetype)initWithScreens:(const DDScreenshot *)screens
                         count:(size_t)count
                      deadline:(dispatch_time_t)deadline {
    if (!(self = [super init])) return nil;
    _screens = count == 1 ? &_single : calloc(count, sizeof(*_screens));
    if (!_screens) return nil;
    for (size_t i = 0; i < count; ++i) {
        _screens[i] = (DDScreenshot){screens[i].display, screens[i].width, screens[i].height, NULL};
    }
    _lock = OS_UNFAIR_LOCK_INIT;
    _done = dispatch_semaphore_create(0);
    if (!_done) return nil;
    _deadline = deadline;
    _pending = count;
    return self;
}

- (void)dealloc {
    if (_screens != &_single) free(_screens);
}

- (BOOL)canSubmit {
    os_unfair_lock_lock(&_lock);
    BOOL open = _status == 0 && dispatch_time(DISPATCH_TIME_NOW, 0) < _deadline;
    os_unfair_lock_unlock(&_lock);
    return open;
}

- (void)fail:(int64_t)status display:(uint32_t)display {
    os_unfair_lock_lock(&_lock);
    BOOL first = _status == 0;
    if (first) {
        if (dispatch_time(DISPATCH_TIME_NOW, 0) >= _deadline) {
            _status = ETIMEDOUT;
        } else {
            _status = status ? status : EIO;
            _failedDisplay = display;
        }
    }
    os_unfair_lock_unlock(&_lock);
    if (first) dispatch_semaphore_signal(_done);
}

- (void)complete:(size_t)index image:(CGImageRef)image error:(NSError *)error {
    os_unfair_lock_lock(&_lock);
    BOOL finished = NO;
    if (_status == 0) {
        if (dispatch_time(DISPATCH_TIME_NOW, 0) >= _deadline) {
            _status = ETIMEDOUT;
            finished = YES;
        } else if (image) {
            _screens[index].image = CGImageRetain(image);
            finished = --_pending == 0;
        } else {
            int64_t code = error.code;
            _status = code ? code : EIO;
            _failedDisplay = _screens[index].display;
            finished = YES;
        }
    }
    os_unfair_lock_unlock(&_lock);
    if (finished) dispatch_semaphore_signal(_done);
}

- (int64_t)takeImages:(DDScreenshot *)screens count:(size_t)count failure:(uint32_t *)failure {
    if (dispatch_semaphore_wait(_done, _deadline) != 0) {
        os_unfair_lock_lock(&_lock);
        // A completion can reach the lock before the deadline and signal after it.
        if (_status == 0 && _pending != 0) _status = ETIMEDOUT;
        os_unfair_lock_unlock(&_lock);
    }
    int64_t status = _status;
    *failure = _failedDisplay;

    for (size_t i = 0; i < count; ++i) {
        CGImageRef image = _screens[i].image;
        _screens[i].image = NULL;
        if (status == 0) screens[i].image = image;
        else if (image) CGImageRelease(image);
    }
    return status;
}
@end

// ScreenCaptureKit is weak-linked. Check the entry point itself so the
// Quartz fallback also works with linkers that omit Clang's availability shim.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
bool dd_has_screenshots(void) {
    static dispatch_once_t once;
    static bool available;
    dispatch_once(&once, ^{
        available = [SCScreenshotManager respondsToSelector:
            @selector(captureImageWithFilter:configuration:completionHandler:)];
    });
    return available;
}

int64_t dd_screenshots(DDScreenshot *screens, size_t count, uint32_t canvas,
                       uint32_t pill, uint32_t *failure) {
    *failure = 0;
    if (!count) return 0;
    @autoreleasepool {
        if (!dd_has_screenshots()) return ENOTSUP;
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC);
        DDCaptureBatch *batch = [[DDCaptureBatch alloc] initWithScreens:screens count:count
            deadline:deadline];
        if (!batch) return ENOMEM;
        [SCShareableContent getShareableContentExcludingDesktopWindows:NO
            onScreenWindowsOnly:NO completionHandler:^(SCShareableContent *content, NSError *err) {
            if (dispatch_time(DISPATCH_TIME_NOW, 0) >= deadline) return;
            if (!content) {
                [batch fail:err ? err.code : EIO display:0];
                return;
            }

            NSArray<SCWindow *> *excluded = @[];
            if (canvas || pill) {
                NSMutableArray<SCWindow *> *matches = [NSMutableArray arrayWithCapacity:2];
                bool needCanvas = canvas != 0, needPill = pill != 0;
                for (SCWindow *window in content.windows) {
                    uint32_t id = window.windowID;
                    if (!id || (id != canvas && id != pill)) continue;
                    [matches addObject:window];
                    if (id == canvas) needCanvas = false;
                    if (id == pill) needPill = false;
                    if (!needCanvas && !needPill) break;
                }
                if (needCanvas || needPill) {
                    [batch fail:INT64_MIN display:0];
                    return;
                }
                excluded = matches;
            }

            NSArray<SCDisplay *> *displays = content.displays;
            for (size_t i = 0; i < count; ++i) {
                const DDScreenshot *screen = &batch->_screens[i];
                SCDisplay *target = nil;
                for (SCDisplay *display in displays) {
                    if (display.displayID == screen->display) {
                        target = display;
                        break;
                    }
                }
                if (!target) {
                    [batch fail:ENODEV display:screen->display];
                    return;
                }
                SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:target
                    excludingWindows:excluded];
                SCStreamConfiguration *config = [SCStreamConfiguration new];
                config.width = screen->width;
                config.height = screen->height;
                config.showsCursor = NO;
                if (!filter || !config) {
                    [batch fail:EIO display:screen->display];
                    return;
                }
                if (![batch canSubmit]) return;
                [SCScreenshotManager captureImageWithFilter:filter configuration:config
                    completionHandler:^(CGImageRef image, NSError *error) {
                    [batch complete:i image:image error:error];
                }];
            }
        }];
        return [batch takeImages:screens count:count failure:failure];
    }
}
#pragma clang diagnostic pop
