/*
 * Inline NSTextInputClient bridge for agistack-opensky-ui on macOS.
 * Adapted from lymvista/DeskDive (MIT OR Apache-2.0); see THIRD_PARTY_LICENSES.
 */
#import <AppKit/AppKit.h>
#include <stdbool.h>
#include <stdint.h>

enum {
    OPENSKY_IME_MARK = 1,
    OPENSKY_IME_INSERT = 2,
    OPENSKY_IME_UNMARK = 3,
    OPENSKY_IME_CANCEL = 4,
    OPENSKY_IME_DELETE = 5,
    OPENSKY_IME_ENTER = 6,
    OPENSKY_IME_DELETE_FORWARD = 7,
    OPENSKY_IME_CURSOR_LEFT = 8,
    OPENSKY_IME_CURSOR_RIGHT = 9,
    OPENSKY_IME_CURSOR_HOME = 10,
    OPENSKY_IME_CURSOR_END = 11,
    OPENSKY_IME_HISTORY_PREV = 12,
    OPENSKY_IME_HISTORY_NEXT = 13,
};

typedef void (*OpenSkyInputCallback)(
    const void *context,
    NSWindow *window,
    uint32_t kind,
    const uint8_t *utf8_bytes,
    size_t utf8_len,
    uint32_t modifier_flags
);

static const NSRange kOpenSkyUnspecified = {NSNotFound, 0};

@interface OpenSkyInputView : NSView <NSTextInputClient> {
@public
    const void *context;
    OpenSkyInputCallback callback;
    BOOL active;
    NSString *document;
    NSRange marked;
    NSRange selection;
    NSRect candidateRect;
    BOOL handlingKey;
    BOOL consumed;
    NSUInteger lastModifiers;
}
@end

@implementation OpenSkyInputView

- (BOOL)acceptsFirstResponder {
    return YES;
}

- (BOOL)needsPanelToBecomeKey {
    return YES;
}

- (BOOL)hasMarkedText {
    return marked.length != 0;
}

- (NSRange)markedRange {
    return marked;
}

- (NSRange)selectedRange {
    return selection;
}

- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText {
    return @[];
}

- (NSInteger)windowLevel {
    return self.window ? self.window.level : 0;
}

- (void)emitKind:(uint32_t)kind value:(id)value {
    if (!active || !callback) {
        return;
    }
    NSString *text = @"";
    if ([value isKindOfClass:NSAttributedString.class]) {
        text = [(NSAttributedString *)value string] ?: @"";
    } else if ([value isKindOfClass:NSString.class]) {
        text = (NSString *)value;
    }
    const char *utf8 = text.UTF8String;
    if (!utf8) {
        return;
    }
    if (handlingKey) {
        consumed = YES;
    }
    size_t len = (size_t)[text lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
    callback(context, self.window, kind, (const uint8_t *)utf8, len, (uint32_t)lastModifiers);
}

- (void)setMarkedText:(id)string
        selectedRange:(NSRange)selectedRange
     replacementRange:(NSRange)replacementRange {
    (void)replacementRange;
    NSString *text = @"";
    if ([string isKindOfClass:NSAttributedString.class]) {
        text = [(NSAttributedString *)string string] ?: @"";
    } else if ([string isKindOfClass:NSString.class]) {
        text = (NSString *)string;
    }
    NSString *doc = document ?: @"";
    NSUInteger oldMarkedLen = (marked.location != NSNotFound) ? MIN(marked.length, doc.length) : 0;
    NSUInteger committedLen = doc.length - oldMarkedLen;
    NSString *prefix = [doc substringToIndex:committedLen];
    document = [prefix stringByAppendingString:text];
    NSUInteger markedLen = text.length;
    NSUInteger markedLoc = document.length >= markedLen ? (document.length - markedLen) : 0;
    marked = markedLen > 0 ? NSMakeRange(markedLoc, markedLen) : kOpenSkyUnspecified;
    NSUInteger selLoc = markedLoc + MIN(selectedRange.location, markedLen);
    NSUInteger selLen = MIN(selectedRange.length, document.length - selLoc);
    selection = NSMakeRange(selLoc, selLen);
    [self emitKind:OPENSKY_IME_MARK value:text];
}

- (void)insertText:(id)string replacementRange:(NSRange)replacementRange {
    (void)replacementRange;
    NSString *text = @"";
    if ([string isKindOfClass:NSAttributedString.class]) {
        text = [(NSAttributedString *)string string] ?: @"";
    } else if ([string isKindOfClass:NSString.class]) {
        text = (NSString *)string;
    }
    NSString *doc = document ?: @"";
    NSUInteger oldMarkedLen = (marked.location != NSNotFound) ? MIN(marked.length, doc.length) : 0;
    NSUInteger committedLen = doc.length - oldMarkedLen;
    NSString *prefix = [doc substringToIndex:committedLen];
    document = [prefix stringByAppendingString:text];
    marked = kOpenSkyUnspecified;
    selection = NSMakeRange(document.length, 0);
    [self emitKind:OPENSKY_IME_INSERT value:text];
}

- (void)unmarkText {
    if (self.hasMarkedText) {
        marked = kOpenSkyUnspecified;
        [self emitKind:OPENSKY_IME_UNMARK value:@""];
    }
}

- (void)cancelOperation:(id)sender {
    (void)sender;
    BOOL wasComposing = self.hasMarkedText;
    marked = kOpenSkyUnspecified;
    [self emitKind:OPENSKY_IME_CANCEL value:@""];
    if (wasComposing) {
        [self.inputContext discardMarkedText];
    }
}

- (void)keyDown:(NSEvent *)event {
    if (!active) {
        return;
    }
    lastModifiers = event.modifierFlags;
    if (event.keyCode == 53 && self.hasMarkedText) {
        [self cancelOperation:self];
        return;
    }
    handlingKey = YES;
    consumed = self.hasMarkedText;
    [self interpretKeyEvents:@[event]];
    handlingKey = NO;
}

- (void)doCommandBySelector:(SEL)selector {
    if (!active || (handlingKey && consumed)) {
        return;
    }
    if (selector == @selector(cancelOperation:)) {
        [self cancelOperation:self];
    } else if (selector == @selector(deleteBackward:)) {
        [self emitKind:OPENSKY_IME_DELETE value:@""];
    } else if (selector == @selector(deleteForward:)) {
        [self emitKind:OPENSKY_IME_DELETE_FORWARD value:@""];
    } else if (selector == @selector(insertNewline:)) {
        [self emitKind:OPENSKY_IME_ENTER value:@""];
    } else if (selector == @selector(moveLeft:)) {
        [self emitKind:OPENSKY_IME_CURSOR_LEFT value:@""];
    } else if (selector == @selector(moveRight:)) {
        [self emitKind:OPENSKY_IME_CURSOR_RIGHT value:@""];
    } else if (selector == @selector(moveToBeginningOfLine:) ||
               selector == @selector(moveToLeftEndOfLine:) ||
               selector == @selector(moveToBeginningOfDocument:)) {
        [self emitKind:OPENSKY_IME_CURSOR_HOME value:@""];
    } else if (selector == @selector(moveToEndOfLine:) ||
               selector == @selector(moveToRightEndOfLine:) ||
               selector == @selector(moveToEndOfDocument:)) {
        [self emitKind:OPENSKY_IME_CURSOR_END value:@""];
    } else if (selector == @selector(moveUp:)) {
        [self emitKind:OPENSKY_IME_HISTORY_PREV value:@""];
    } else if (selector == @selector(moveDown:)) {
        [self emitKind:OPENSKY_IME_HISTORY_NEXT value:@""];
    } else {
        [super doCommandBySelector:selector];
    }
}

- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range
                                                actualRange:(NSRangePointer)actualRange {
    if (actualRange) {
        *actualRange = kOpenSkyUnspecified;
    }
    if (!document || range.location > document.length ||
        range.length > document.length - range.location) {
        return nil;
    }
    if (actualRange) {
        *actualRange = range;
    }
    return [[NSAttributedString alloc] initWithString:[document substringWithRange:range]];
}

- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actualRange {
    NSRect local = candidateRect;
    NSRange covered = selection;
    if (range.length == 0) {
        local.origin.x += local.size.width;
        local.size.width = 0;
        covered = NSMakeRange(NSMaxRange(selection), 0);
    }
    if (actualRange) {
        *actualRange = covered;
    }
    NSWindow *window = self.window;
    if (!window || !active) {
        return NSZeroRect;
    }
    return [window convertRectToScreen:local];
}

- (NSUInteger)characterIndexForPoint:(NSPoint)point {
    NSRect box = [self firstRectForCharacterRange:selection actualRange:NULL];
    return NSPointInRect(point, NSInsetRect(box, -1.0, 0.0)) ? selection.location : NSNotFound;
}

@end

void opensky_input_install(NSWindow *window, const void *context, OpenSkyInputCallback callback) {
    if (!window) {
        return;
    }
    NSRect bounds = window.contentView ? window.contentView.bounds : NSMakeRect(0, 0, 1, 1);
    OpenSkyInputView *view = [[OpenSkyInputView alloc] initWithFrame:bounds];
    view->context = context;
    view->callback = callback;
    view->active = NO;
    view->document = @"";
    view->marked = kOpenSkyUnspecified;
    view->selection = NSMakeRange(0, 0);
    view->candidateRect = NSMakeRect(16, 16, 200, 24);
    view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    window.contentView = view;
}

void opensky_input_uninstall(NSWindow *window) {
    if (!window || ![window.contentView isKindOfClass:OpenSkyInputView.class]) {
        return;
    }
    OpenSkyInputView *view = (OpenSkyInputView *)window.contentView;
    view->active = NO;
    view->context = NULL;
    view->callback = NULL;
    view->document = @"";
    view->marked = kOpenSkyUnspecified;
    view->selection = NSMakeRange(0, 0);
    [view.inputContext discardMarkedText];
    [window makeFirstResponder:nil];
    window.contentView = [[NSView alloc] initWithFrame:view.frame];
}

void opensky_input_sync(
    NSWindow *window,
    const uint8_t *utf8_bytes,
    size_t utf8_len,
    NSUInteger marked_len,
    NSUInteger selection_loc
) {
    if (!window || ![window.contentView isKindOfClass:OpenSkyInputView.class]) {
        return;
    }
    OpenSkyInputView *view = (OpenSkyInputView *)window.contentView;
    NSString *text = [[NSString alloc] initWithBytes:utf8_bytes
                                              length:utf8_len
                                            encoding:NSUTF8StringEncoding];
    view->document = text ?: @"";
    NSUInteger docLen = view->document.length;
    NSUInteger clampedMarked = MIN(marked_len, docLen);
    NSUInteger markedLoc = docLen - clampedMarked;
    view->marked = clampedMarked > 0 ? NSMakeRange(markedLoc, clampedMarked) : kOpenSkyUnspecified;
    view->selection = NSMakeRange(MIN(selection_loc, docLen), 0);
}

void opensky_input_anchor(NSWindow *window, double x, double y, double width, double height) {
    if (!window || ![window.contentView isKindOfClass:OpenSkyInputView.class]) {
        return;
    }
    OpenSkyInputView *view = (OpenSkyInputView *)window.contentView;
    view->candidateRect = NSMakeRect(x, y, width, height);
    if (view->active) {
        [view.inputContext invalidateCharacterCoordinates];
    }
}

bool opensky_input_focus(NSWindow *window, bool editing, bool discard) {
    if (!window || ![window.contentView isKindOfClass:OpenSkyInputView.class]) {
        return false;
    }
    OpenSkyInputView *view = (OpenSkyInputView *)window.contentView;
    view->active = editing ? YES : NO;
    if (!editing && discard) {
        view->document = @"";
        view->marked = kOpenSkyUnspecified;
        view->selection = NSMakeRange(0, 0);
        [view.inputContext discardMarkedText];
    }
    if (editing) {
        [window orderFrontRegardless];
        [window makeKeyWindow];
    }
    if (![window makeFirstResponder:(editing ? view : nil)]) {
        return false;
    }
    if (editing) {
        [view.inputContext invalidateCharacterCoordinates];
    }
    return true;
}
