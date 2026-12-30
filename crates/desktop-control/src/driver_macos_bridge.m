// macOS Objective-C ARC bridge for dynamically loaded ScreenCaptureKit
// (SCContentFilter HUD window exclusion + SCScreenshotManager), Vision OCR
// (VNRecognizeTextRequest), and AVFoundation microphone authorization status.
//
// Zero compile-time link dependency on ScreenCaptureKit (loaded dynamically
// via NSBundle/dlopen + NSClassFromString) so macOS 11-13 falls back cleanly
// to Quartz without requiring -weak_framework flags in downstream binaries.
// Zero Security / Keychain framework usage.

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <Vision/Vision.h>
#include <dlfcn.h>
#include <errno.h>
#include <math.h>
#include <os/lock.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

@protocol AGISCWindow <NSObject>
- (uint32_t)windowID;
- (CGRect)frame;
@end

@protocol AGISCDisplay <NSObject>
- (uint32_t)displayID;
- (NSInteger)width;
- (NSInteger)height;
@end

@protocol AGISCShareableContent <NSObject>
- (NSArray<id<AGISCDisplay>> *)displays;
- (NSArray<id<AGISCWindow>> *)windows;
@end

@protocol AGISCShareableContentClass <NSObject>
- (void)getShareableContentExcludingDesktopWindows:(BOOL)excludeDesktopWindows
                               onScreenWindowsOnly:(BOOL)onScreenWindowsOnly
                                 completionHandler:(void (^)(id<AGISCShareableContent> _Nullable,
                                                             NSError * _Nullable))completionHandler;
@end

@protocol AGISCContentFilterInstance <NSObject>
- (instancetype)initWithDisplay:(id)display excludingWindows:(NSArray *)excluded;
- (instancetype)initWithDesktopIndependentWindow:(id)window;
@end

@protocol AGISCStreamConfiguration <NSObject>
@property(nonatomic) size_t width;
@property(nonatomic) size_t height;
@property(nonatomic) BOOL showsCursor;
@end

@protocol AGISCScreenshotManagerClass <NSObject>
- (void)captureImageWithFilter:(id)filter
                 configuration:(id)configuration
             completionHandler:(void (^)(CGImageRef _Nullable, NSError * _Nullable))completionHandler;
@end

static void agistack_load_sck_once(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        if (!NSClassFromString(@"SCScreenshotManager")) {
            NSBundle *bundle = [NSBundle
                bundleWithPath:@"/System/Library/Frameworks/ScreenCaptureKit.framework"];
            if (bundle) {
                [bundle load];
            } else {
                dlopen("/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit",
                       RTLD_LAZY | RTLD_LOCAL);
            }
        }
    });
}

bool agistack_macos_sc_available(void) {
    static dispatch_once_t once;
    static bool available = false;
    dispatch_once(&once, ^{
        @autoreleasepool {
            agistack_load_sck_once();
            Class manager = NSClassFromString(@"SCScreenshotManager");
            Class content = NSClassFromString(@"SCShareableContent");
            Class filter = NSClassFromString(@"SCContentFilter");
            Class config = NSClassFromString(@"SCStreamConfiguration");
            available = manager != Nil && content != Nil && filter != Nil && config != Nil &&
                        [manager respondsToSelector:
                            @selector(captureImageWithFilter:configuration:completionHandler:)];
        }
    });
    return available;
}

@interface AGICaptureState : NSObject {
    os_unfair_lock _lock;
    dispatch_semaphore_t _done;
    BOOL _finished;
    int64_t _status;
    CGImageRef _image;
}
- (void)completeWithImage:(CGImageRef)image status:(int64_t)status;
- (int64_t)waitUntil:(dispatch_time_t)deadline outImage:(CGImageRef *)outImage;
@end

@implementation AGICaptureState
- (instancetype)init {
    if ((self = [super init])) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _done = dispatch_semaphore_create(0);
        if (!_done) return nil;
    }
    return self;
}

- (void)dealloc {
    if (_image != NULL) {
        CGImageRelease(_image);
        _image = NULL;
    }
}

- (void)completeWithImage:(CGImageRef)image status:(int64_t)status {
    BOOL shouldSignal = NO;
    os_unfair_lock_lock(&_lock);
    if (!_finished) {
        _finished = YES;
        _status = status;
        if (status == 0 && image != NULL) {
            _image = CGImageRetain(image);
        }
        shouldSignal = YES;
    }
    os_unfair_lock_unlock(&_lock);
    if (shouldSignal) {
        dispatch_semaphore_signal(_done);
    }
}

- (int64_t)waitUntil:(dispatch_time_t)deadline outImage:(CGImageRef *)outImage {
    (void)dispatch_semaphore_wait(_done, deadline);
    CGImageRef image = NULL;
    int64_t status = ETIMEDOUT;
    os_unfair_lock_lock(&_lock);
    if (!_finished) {
        _finished = YES;
        _status = ETIMEDOUT;
    }
    status = _status;
    image = _image;
    _image = NULL;
    os_unfair_lock_unlock(&_lock);
    if (status == 0 && image != NULL && outImage != NULL) {
        *outImage = image;
        return 0;
    }
    if (image != NULL) {
        CGImageRelease(image);
    }
    return status != 0 ? status : EIO;
}
@end

// Captures a single display (target_window_id == 0) excluding HUD CGWindowIDs
// via SCContentFilter, or a single window (target_window_id != 0) via
// initWithDesktopIndependentWindow:. On success transfers one +1 CGImageRef to *out_image.
int64_t agistack_macos_sc_capture(uint32_t target_display_id,
                                  uint32_t target_window_id,
                                  uint32_t target_width,
                                  uint32_t target_height,
                                  const uint32_t *excluded_ids,
                                  size_t excluded_count,
                                  CGImageRef *out_image) {
    if (out_image == NULL) return EINVAL;
    *out_image = NULL;
    if (excluded_count > 0 && excluded_ids == NULL) return EINVAL;

    @autoreleasepool {
        if (!agistack_macos_sc_available()) return ENOTSUP;

        Class contentCls = NSClassFromString(@"SCShareableContent");
        Class filterCls = NSClassFromString(@"SCContentFilter");
        Class configCls = NSClassFromString(@"SCStreamConfiguration");
        Class managerCls = NSClassFromString(@"SCScreenshotManager");
        if (!contentCls || !filterCls || !configCls || !managerCls) return ENOTSUP;

        NSMutableSet<NSNumber *> *excludedSet =
            [NSMutableSet setWithCapacity:excluded_count];
        for (size_t i = 0; i < excluded_count; ++i) {
            if (excluded_ids[i] != 0) {
                [excludedSet addObject:@(excluded_ids[i])];
            }
        }

        AGICaptureState *state = [AGICaptureState new];
        if (!state) return ENOMEM;

        BOOL needAllWindows = (excludedSet.count > 0 || target_window_id != 0);
        [(id<AGISCShareableContentClass>)(id)contentCls
            getShareableContentExcludingDesktopWindows:!needAllWindows
                                   onScreenWindowsOnly:!needAllWindows
                                     completionHandler:^(id<AGISCShareableContent> content,
                                                         NSError *error) {
            if (error || !content) {
                int64_t code = error && error.code ? (int64_t)error.code : EIO;
                [state completeWithImage:NULL status:code];
                return;
            }

            id filter = nil;
            size_t cfgWidth = (size_t)target_width;
            size_t cfgHeight = (size_t)target_height;

            if (target_window_id != 0) {
                id<AGISCWindow> matchedWindow = nil;
                for (id<AGISCWindow> w in [content windows]) {
                    if ([w windowID] == target_window_id) {
                        matchedWindow = w;
                        break;
                    }
                }
                if (!matchedWindow) {
                    [state completeWithImage:NULL status:ENOENT];
                    return;
                }
                if (cfgWidth == 0 || cfgHeight == 0) {
                    CGRect frame = [matchedWindow frame];
                    if (frame.size.width >= 1.0 && frame.size.height >= 1.0) {
                        cfgWidth = (size_t)llround(frame.size.width);
                        cfgHeight = (size_t)llround(frame.size.height);
                    }
                }
                filter = [(id<AGISCContentFilterInstance>)[filterCls alloc]
                    initWithDesktopIndependentWindow:matchedWindow];
            } else {
                id<AGISCDisplay> matchedDisplay = nil;
                NSArray<id<AGISCDisplay>> *displays = [content displays];
                for (id<AGISCDisplay> d in displays) {
                    if (target_display_id == 0 || [d displayID] == target_display_id) {
                        matchedDisplay = d;
                        break;
                    }
                }
                if (!matchedDisplay) {
                    [state completeWithImage:NULL status:ENODEV];
                    return;
                }
                if (cfgWidth == 0 || cfgHeight == 0) {
                    NSInteger dw = [matchedDisplay width];
                    NSInteger dh = [matchedDisplay height];
                    if (dw > 0 && dh > 0) {
                        cfgWidth = (size_t)dw;
                        cfgHeight = (size_t)dh;
                    }
                }
                NSMutableArray *excludedWindows =
                    [NSMutableArray arrayWithCapacity:excludedSet.count];
                if (excludedSet.count > 0) {
                    for (id<AGISCWindow> w in [content windows]) {
                        if ([excludedSet containsObject:@([w windowID])]) {
                            [excludedWindows addObject:w];
                        }
                    }
                }
                filter = [(id<AGISCContentFilterInstance>)[filterCls alloc]
                    initWithDisplay:matchedDisplay
                    excludingWindows:excludedWindows];
            }

            if (!filter) {
                [state completeWithImage:NULL status:EIO];
                return;
            }

            id<AGISCStreamConfiguration> config =
                (id<AGISCStreamConfiguration>)[configCls new];
            if (!config) {
                [state completeWithImage:NULL status:ENOMEM];
                return;
            }
            if (cfgWidth > 0 && cfgHeight > 0) {
                config.width = cfgWidth;
                config.height = cfgHeight;
            }
            config.showsCursor = NO;

            [(id<AGISCScreenshotManagerClass>)(id)managerCls
                captureImageWithFilter:filter
                         configuration:config
                     completionHandler:^(CGImageRef image, NSError *capError) {
                if (capError || image == NULL) {
                    int64_t code = capError && capError.code ? (int64_t)capError.code : EIO;
                    [state completeWithImage:NULL status:code];
                } else {
                    [state completeWithImage:image status:0];
                }
            }];
        }];

        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC);
        return [state waitUntil:deadline outImage:out_image];
    }
}

void agistack_macos_request_microphone(void) {
    @autoreleasepool {
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                                 completionHandler:^(BOOL granted) { (void)granted; }];
    }
}

int64_t agistack_macos_microphone_status(void) {
    @autoreleasepool {
        return (int64_t)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
    }
}

// Runs fast Vision text recognition over PNG/JPEG bytes and writes JSON:
// {"width":W,"height":H,"truncated":bool,"rows":[{"text":...,"bounds":[x,y,w,h]}]}
size_t agistack_macos_vision_ocr(const uint8_t *image_bytes,
                                 size_t length,
                                 uint32_t width,
                                 uint32_t height,
                                 uint8_t *output,
                                 size_t capacity) {
    if (image_bytes == NULL || length == 0 || output == NULL || capacity == 0 ||
        width == 0 || height == 0) {
        return 0;
    }
    @autoreleasepool {
        NSData *data = [NSData dataWithBytes:image_bytes length:length];
        if (!data) return 0;

        VNImageRequestHandler *handler =
            [[VNImageRequestHandler alloc] initWithData:data options:@{}];
        if (!handler) return 0;

        VNRecognizeTextRequest *request = [VNRecognizeTextRequest new];
        request.recognitionLevel = VNRequestTextRecognitionLevelFast;
        request.usesLanguageCorrection = NO;
        if (![handler performRequests:@[request] error:NULL]) return 0;

        NSMutableArray *rows = [NSMutableArray arrayWithCapacity:64];
        BOOL truncated = NO;
        NSCharacterSet *ws = NSCharacterSet.whitespaceAndNewlineCharacterSet;
        NSCharacterSet *ctrl = NSCharacterSet.controlCharacterSet;
        for (VNRecognizedTextObservation *obs in request.results) {
            NSString *text = [obs topCandidates:1].firstObject.string;
            if (!text || ![text stringByTrimmingCharactersInSet:ws].length ||
                [text rangeOfCharacterFromSet:ctrl].location != NSNotFound) {
                continue;
            }
            CGRect box = obs.boundingBox;
            double x = box.origin.x;
            double y = box.origin.y;
            double right = x + box.size.width;
            double top = y + box.size.height;
            const double tol = 1e-6;
            if (!isfinite(x) || !isfinite(y) || !isfinite(right) || !isfinite(top) ||
                x < -tol || y < -tol || right > 1.0 + tol || top > 1.0 + tol) {
                continue;
            }
            x = fmax(x, 0.0);
            y = fmax(y, 0.0);
            right = fmin(right, 1.0);
            top = fmin(top, 1.0);
            if (right <= x || top <= y) continue;
            if (rows.count == 64) {
                truncated = YES;
                break;
            }
            [rows addObject:@{
                @"text": text,
                @"bounds": @[@(x), @(y), @(right - x), @(top - y)],
            }];
        }

        NSDictionary *payload = @{
            @"width": @(width),
            @"height": @(height),
            @"rows": rows,
            @"truncated": @(truncated),
        };
        NSData *json = [NSJSONSerialization dataWithJSONObject:payload options:0 error:NULL];
        if (!json || json.length == 0 || json.length > capacity) return 0;
        memcpy(output, json.bytes, json.length);
        return json.length;
    }
}

bool agistack_macos_ax_trusted_with_prompt(bool prompt) {
    @autoreleasepool {
        NSDictionary *opts = @{(__bridge id)kAXTrustedCheckOptionPrompt: @(prompt)};
        return AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts) ? true : false;
    }
}

static size_t agistack_copy_nsstring(NSString *str, char *buf, size_t capacity) {
    if (!str || !buf || capacity == 0) return 0;
    const char *utf8 = str.UTF8String;
    if (!utf8) return 0;
    size_t len = strlen(utf8);
    if (len >= capacity) {
        len = capacity - 1;
        while (len > 0 && (((unsigned char)utf8[len]) & 0xC0) == 0x80) {
            len--;
        }
    }
    memcpy(buf, utf8, len);
    buf[len] = '\0';
    return len;
}

size_t agistack_macos_bundle_id_for_pid(int32_t pid, char *buf, size_t capacity) {
    if (pid <= 0 || !buf || capacity == 0) return 0;
    @autoreleasepool {
        NSRunningApplication *app =
            [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (!app || app.processIdentifier != (pid_t)pid) return 0;
        return agistack_copy_nsstring(app.bundleIdentifier, buf, capacity);
    }
}

bool agistack_macos_frontmost_app(int32_t *out_pid,
                                  char *bundle_buf,
                                  size_t bundle_cap,
                                  char *name_buf,
                                  size_t name_cap) {
    if (!out_pid) return false;
    *out_pid = 0;
    if (bundle_buf && bundle_cap > 0) bundle_buf[0] = '\0';
    if (name_buf && name_cap > 0) name_buf[0] = '\0';
    @autoreleasepool {
        NSRunningApplication *app = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (!app || app.processIdentifier <= 0) return false;
        *out_pid = (int32_t)app.processIdentifier;
        (void)agistack_copy_nsstring(app.bundleIdentifier, bundle_buf, bundle_cap);
        (void)agistack_copy_nsstring(app.localizedName, name_buf, name_cap);
        return true;
    }
}

