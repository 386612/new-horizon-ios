//! `UITextPosition` and `UITextRange` for the game view's `UITextInput`
//! conformance (see `view.rs`), plus the offset bookkeeping they share.
//!
//! The view's document is only the composition (marked) text: committed
//! text is forwarded to the game as key or `Ime` events at once and never
//! stored, so a position is a UTF-16 offset into the marked string (the
//! unit `NSString` ranges and UIKit's marked-text selection use), and
//! every position in circulation was made here.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{declare_class, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{MainThreadMarker, NSObject};
use objc2_ui_kit::{
    UITextDirection, UITextGranularity, UITextInputTokenizer, UITextPosition, UITextRange,
};

/// The main-thread marker for the current thread. Every caller is a
/// UIKit callback or a method one reached, so the marker always
/// exists; the unchecked fallback only keeps a surprise from becoming
/// a panic inside a text-input callback.
fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().unwrap_or_else(|| {
        // SAFETY: As documented above, these types are only ever
        // touched from UIKit's main-thread text-input callbacks.
        unsafe { MainThreadMarker::new_unchecked() }
    })
}

declare_class!(
    pub(crate) struct WinitTextPosition;

    unsafe impl ClassType for WinitTextPosition {
        #[inherits(NSObject)]
        type Super = UITextPosition;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextPosition";
    }

    impl DeclaredClass for WinitTextPosition {
        type Ivars = Cell<isize>;
    }
);

impl WinitTextPosition {
    pub(crate) fn new(offset: isize) -> Retained<Self> {
        let this = mtm().alloc().set_ivars(Cell::new(offset));
        unsafe { msg_send_id![super(this), init] }
    }

    pub(crate) fn offset(&self) -> isize {
        self.ivars().get()
    }
}

declare_class!(
    pub(crate) struct WinitTextRange;

    unsafe impl ClassType for WinitTextRange {
        #[inherits(NSObject)]
        type Super = UITextRange;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextRange";
    }

    impl DeclaredClass for WinitTextRange {
        type Ivars = (Cell<isize>, Cell<isize>);
    }

    unsafe impl WinitTextRange {
        #[method_id(start)]
        fn start(&self) -> Retained<UITextPosition> {
            let position = WinitTextPosition::new(self.ivars().0.get());
            unsafe { Retained::cast(position) }
        }

        #[method_id(end)]
        fn end(&self) -> Retained<UITextPosition> {
            let position = WinitTextPosition::new(self.ivars().1.get());
            unsafe { Retained::cast(position) }
        }

        #[method(isEmpty)]
        fn is_empty(&self) -> bool {
            self.ivars().0.get() >= self.ivars().1.get()
        }
    }
);

impl WinitTextRange {
    pub(crate) fn new(start: isize, end: isize) -> Retained<Self> {
        let this = mtm().alloc().set_ivars((Cell::new(start), Cell::new(end)));
        unsafe { msg_send_id![super(this), init] }
    }

    pub(crate) fn offsets(&self) -> (isize, isize) {
        (self.ivars().0.get(), self.ivars().1.get())
    }
}

/// The offset a position carries. Positions only ever come from this
/// module, so a foreign one reads as the document's start.
pub(crate) fn position_offset(position: &UITextPosition) -> isize {
    if position.isKindOfClass(WinitTextPosition::class()) {
        // SAFETY: The class check just proved the dynamic type.
        let position = unsafe { &*(position as *const UITextPosition as *const WinitTextPosition) };
        position.offset()
    } else {
        0
    }
}

/// The offsets a range carries; a foreign range reads as empty.
pub(crate) fn range_offsets(range: &UITextRange) -> (isize, isize) {
    if range.isKindOfClass(WinitTextRange::class()) {
        // SAFETY: The class check just proved the dynamic type.
        let range = unsafe { &*(range as *const UITextRange as *const WinitTextRange) };
        range.offsets()
    } else {
        (0, 0)
    }
}

/// The length of `s` in UTF-16 code units, the unit UIKit offsets use.
pub(crate) fn utf16_len(s: &str) -> isize {
    s.chars().map(|c| c.len_utf16() as isize).sum()
}

/// The byte offset in `s` for a UTF-16 offset, clamped to the string and
/// rounded up to a whole character (an offset inside a surrogate pair
/// reads as just past that character).
pub(crate) fn utf16_to_byte(s: &str, utf16_offset: isize) -> usize {
    if utf16_offset <= 0 {
        return 0;
    }
    let mut units = 0;
    let mut bytes = 0;
    for c in s.chars() {
        if units >= utf16_offset {
            break;
        }
        units += c.len_utf16() as isize;
        bytes += c.len_utf8();
    }
    bytes.min(s.len())
}

/// The UTF-16 offset in `s` for a byte offset. Counts whole
/// characters, so a mid-character offset reads as just past that
/// character instead of slicing the string at a non-boundary.
pub(crate) fn byte_to_utf16(s: &str, byte_offset: usize) -> isize {
    let mut units = 0;
    let mut bytes = 0;
    for c in s.chars() {
        if bytes >= byte_offset {
            break;
        }
        bytes += c.len_utf8();
        units += c.len_utf16() as isize;
    }
    units
}

declare_class!(
    /// The view's `UITextInputTokenizer`: a minimal tokenizer over the
    /// composition-only document, instead of a
    /// `UITextInputStringTokenizer` reaching back into the view's
    /// position methods in ways this backend cannot exercise off a
    /// device. Every offset is a boundary, nothing sits inside a text
    /// unit, and a boundary walk stays where it started.
    pub(crate) struct WinitTextTokenizer;

    unsafe impl ClassType for WinitTextTokenizer {
        type Super = NSObject;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextTokenizer";
    }

    impl DeclaredClass for WinitTextTokenizer {
        type Ivars = ();
    }

    unsafe impl NSObjectProtocol for WinitTextTokenizer {}

    unsafe impl UITextInputTokenizer for WinitTextTokenizer {
        #[method_id(rangeEnclosingPosition:withGranularity:inDirection:)]
        fn range_enclosing_position_with_granularity_in_direction(
            &self,
            position: &UITextPosition,
            _granularity: UITextGranularity,
            _direction: UITextDirection,
        ) -> Option<Retained<UITextRange>> {
            let offset = position_offset(position);
            let range = WinitTextRange::new(offset, offset);
            Some(unsafe { Retained::cast(range) })
        }

        #[method(isPosition:atBoundary:inDirection:)]
        fn is_position_at_boundary_in_direction(
            &self,
            _position: &UITextPosition,
            _granularity: UITextGranularity,
            _direction: UITextDirection,
        ) -> bool {
            true
        }

        #[method_id(positionFromPosition:toBoundary:inDirection:)]
        fn position_from_position_to_boundary_in_direction(
            &self,
            position: &UITextPosition,
            _granularity: UITextGranularity,
            _direction: UITextDirection,
        ) -> Option<Retained<UITextPosition>> {
            let position = WinitTextPosition::new(position_offset(position));
            Some(unsafe { Retained::cast(position) })
        }

        #[method(isPosition:withinTextUnit:inDirection:)]
        fn is_position_within_text_unit_in_direction(
            &self,
            _position: &UITextPosition,
            _granularity: UITextGranularity,
            _direction: UITextDirection,
        ) -> bool {
            false
        }
    }
);

impl WinitTextTokenizer {
    pub(crate) fn new() -> Retained<Self> {
        let this = mtm().alloc().set_ivars(());
        unsafe { msg_send_id![super(this), init] }
    }
}
