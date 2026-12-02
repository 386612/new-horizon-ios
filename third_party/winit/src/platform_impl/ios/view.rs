#![allow(clippy::unnecessary_cast)]
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{ClassType, DeclaredClass, declare_class, msg_send, msg_send_id, mutability, sel};
use objc2_foundation::{
    CGFloat, CGPoint, CGRect, CGSize, MainThreadMarker, NSArray, NSAttributedStringKey,
    NSComparisonResult, NSDictionary, NSObject, NSRange, NSSet, NSString,
};
use objc2_ui_kit::{
    UICoordinateSpace, UIEvent, UIForceTouchCapability, UIGestureRecognizer,
    UIGestureRecognizerDelegate, UIGestureRecognizerState, UIHoverGestureRecognizer, UIKeyInput,
    UIPanGestureRecognizer, UIPinchGestureRecognizer, UIPress, UIPressesEvent, UIResponder,
    UIRotationGestureRecognizer, UITapGestureRecognizer, UITextInput, UITextInputDelegate,
    UITextInputTokenizer, UITextInputTraits, UITextLayoutDirection, UITextPosition, UITextRange,
    UITextSelectionRect, UITouch, UITouchPhase, UITouchType, UITraitEnvironment, UIView,
};

use super::app_state::{self, EventWrapper};
use super::gesture_delta::{GestureDelta, PanDelta};
use super::text_input::{self, WinitTextPosition, WinitTextRange, WinitTextTokenizer};
use super::window::WinitUIWindow;
use crate::dpi::PhysicalPosition;
use crate::event::{ElementState, Event, Force, Ime, KeyEvent, Touch, TouchPhase, WindowEvent};
use crate::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};
use crate::platform_impl::KeyEventExtra;
use crate::platform_impl::platform::DEVICE_ID;
use crate::window::{WindowAttributes, WindowId as RootWindowId};

pub struct WinitViewState {
    pinch_gesture_recognizer: RefCell<Option<Retained<UIPinchGestureRecognizer>>>,
    doubletap_gesture_recognizer: RefCell<Option<Retained<UITapGestureRecognizer>>>,
    rotation_gesture_recognizer: RefCell<Option<Retained<UIRotationGestureRecognizer>>>,
    pan_gesture_recognizer: RefCell<Option<Retained<UIPanGestureRecognizer>>>,

    rotation_delta: GestureDelta<1>,
    pinch_delta: GestureDelta<1>,
    pan_delta: PanDelta,
    ime_allowed: Cell<bool>,
    hidden_input: Retained<UIView>,
    /// The `UITextInput` composition (marked) text. Committed text is
    /// forwarded to the game at once, so this is the view's whole
    /// document; positions are UTF-16 offsets into it.
    marked_text: RefCell<Option<String>>,
    /// The selection within the composition, as UTF-16 offsets.
    text_selection: Cell<(isize, isize)>,
    input_delegate: RefCell<Option<Retained<ProtocolObject<dyn UITextInputDelegate>>>>,
    text_tokenizer: RefCell<Option<Retained<ProtocolObject<dyn UITextInputTokenizer>>>>,
    held_keys: RefCell<HashMap<usize, KeyEvent>>,
    mouse: super::hardware_mouse::Mouse,
}

fn gesture_phase(state: UIGestureRecognizerState) -> Option<TouchPhase> {
    Some(match state {
        UIGestureRecognizerState::Began => TouchPhase::Started,
        UIGestureRecognizerState::Changed => TouchPhase::Moved,
        UIGestureRecognizerState::Ended => TouchPhase::Ended,
        UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
            TouchPhase::Cancelled
        }
        _ => return None,
    })
}

declare_class!(
    pub(crate) struct WinitView;

    unsafe impl ClassType for WinitView {
        #[inherits(UIResponder, NSObject)]
        type Super = UIView;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitUIView";
    }

    impl DeclaredClass for WinitView {
        type Ivars = WinitViewState;
    }

    unsafe impl WinitView {
        #[method(drawRect:)]
        fn draw_rect(&self, rect: CGRect) {
            if let Some(window) = self.window() {
                app_state::handle_nonuser_event(
                    MainThreadMarker::from(self),
                    EventWrapper::StaticEvent(Event::WindowEvent {
                        window_id: RootWindowId(window.id()),
                        event: WindowEvent::RedrawRequested,
                    }),
                );
            }
            let _: () = unsafe { msg_send![super(self), drawRect: rect] };
        }

        #[method(layoutSubviews)]
        fn layout_subviews(&self) {
            let mtm = MainThreadMarker::new().unwrap();
            let _: () = unsafe { msg_send![super(self), layoutSubviews] };

            let Some(window) = self.window() else { return };
            let window_bounds = window.bounds();
            // If the app is started in landscape, the view frame and window bounds can be mismatched.
            // The view frame will be in portrait and the window bounds in landscape. So apply the
            // window bounds to the view frame to make it consistent.
            let view_frame = self.frame();
            if view_frame != window_bounds {
                self.setFrame(window_bounds);
            }

            // Match Window::inner_size, the Metal layer, and view-local input.
            // Query after correcting the frame so rotation cannot report old bounds.
            let bounds = self.bounds();
            let size = crate::dpi::LogicalSize {
                width: bounds.size.width as f64,
                height: bounds.size.height as f64,
            }
            .to_physical(self.contentScaleFactor() as f64);

            app_state::handle_nonuser_event(
                mtm,
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::Resized(size),
                }),
            );
        }

        #[method(setContentScaleFactor:)]
        fn set_content_scale_factor(&self, untrusted_scale_factor: CGFloat) {
            let mtm = MainThreadMarker::new().unwrap();
            let _: () =
                unsafe { msg_send![super(self), setContentScaleFactor: untrusted_scale_factor] };

            // `window` is null when `setContentScaleFactor` is invoked prior to `[UIWindow
            // makeKeyAndVisible]` at window creation time (either manually or internally by
            // UIKit when the `UIView` is first created), in which case we send no events here
            let window = match self.window() {
                Some(window) => window,
                None => return,
            };
            // `setContentScaleFactor` may be called with a value of 0, which means "reset the
            // content scale factor to a device-specific default value", so we can't use the
            // parameter here. We can query the actual factor using the getter
            let scale_factor = self.contentScaleFactor();
            assert!(
                !scale_factor.is_nan()
                    && scale_factor.is_finite()
                    && scale_factor.is_sign_positive()
                    && scale_factor > 0.0,
                "invalid scale_factor set on UIView",
            );
            let scale_factor = scale_factor as f64;
            let bounds = self.bounds();
            let size = crate::dpi::LogicalSize {
                width: bounds.size.width as f64,
                height: bounds.size.height as f64,
            };
            let window_id = RootWindowId(window.id());
            app_state::handle_nonuser_events(
                mtm,
                std::iter::once(EventWrapper::ScaleFactorChanged(
                    app_state::ScaleFactorChanged {
                        window,
                        scale_factor,
                        suggested_size: size.to_physical(scale_factor),
                    },
                ))
                .chain(std::iter::once(EventWrapper::StaticEvent(
                    Event::WindowEvent {
                        window_id,
                        event: WindowEvent::Resized(size.to_physical(scale_factor)),
                    },
                ))),
            );
        }

        #[method(touchesBegan:withEvent:)]
        fn touches_began(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.handle_touches(touches)
        }

        #[method(touchesMoved:withEvent:)]
        fn touches_moved(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.handle_touches(touches)
        }

        #[method(touchesEnded:withEvent:)]
        fn touches_ended(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.handle_touches(touches)
        }

        #[method(touchesCancelled:withEvent:)]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.handle_touches(touches)
        }

        #[method(pinchGesture:)]
        fn pinch_gesture(&self, recognizer: &UIPinchGestureRecognizer) {
            let Some(window) = self.window() else { return };

            let Some(phase) = gesture_phase(recognizer.state()) else { return };
            let Some([delta]) = self.ivars().pinch_delta.update(phase, [recognizer.scale()]) else { return };

            let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::PinchGesture {
                    device_id: DEVICE_ID,
                    delta,
                    phase,
                },
            });

            let mtm = MainThreadMarker::new().unwrap();
            app_state::handle_nonuser_event(mtm, gesture_event);
        }

        #[method(doubleTapGesture:)]
        fn double_tap_gesture(&self, recognizer: &UITapGestureRecognizer) {
            let Some(window) = self.window() else { return };

            if recognizer.state() == UIGestureRecognizerState::Ended {
                let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::DoubleTapGesture {
                        device_id: DEVICE_ID,
                    },
                });

                let mtm = MainThreadMarker::new().unwrap();
                app_state::handle_nonuser_event(mtm, gesture_event);
            }
        }

        #[method(rotationGesture:)]
        fn rotation_gesture(&self, recognizer: &UIRotationGestureRecognizer) {
            let Some(window) = self.window() else { return };

            let Some(phase) = gesture_phase(recognizer.state()) else { return };
            let Some([delta]) = self.ivars().rotation_delta.update(phase, [recognizer.rotation()]) else { return };

            // Make delta negative to match macos, convert to degrees
            let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::RotationGesture {
                    device_id: DEVICE_ID,
                    delta: -delta.to_degrees() as _,
                    phase,
                },
            });

            let mtm = MainThreadMarker::new().unwrap();
            app_state::handle_nonuser_event(mtm, gesture_event);
        }

        #[method(panGesture:)]
        fn pan_gesture(&self, recognizer: &UIPanGestureRecognizer) {
            let Some(window) = self.window() else { return };

            let translation = recognizer.translationInView(Some(self));

            let Some(phase) = gesture_phase(recognizer.state()) else { return };
            let Some([dx, dy]) = self.ivars().pan_delta.update(
                phase,
                [translation.x, translation.y],
                self.contentScaleFactor(),
            ) else { return };

            let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::PanGesture {
                    device_id: DEVICE_ID,
                    delta: PhysicalPosition::new(dx as _, dy as _),
                    phase,
                },
            });

            let mtm = MainThreadMarker::new().unwrap();
            app_state::handle_nonuser_event(mtm, gesture_event);
        }

        // Remain a responder during gameplay while an empty input view hides the software keyboard.
        #[method(inputView)]
        fn input_view(&self) -> Option<&UIView> {
            if self.ivars().ime_allowed.get() { None } else { Some(&*self.ivars().hidden_input) }
        }

        #[method(didMoveToWindow)]
        fn did_move_to_window(&self) {
            let _: () = unsafe { msg_send![super(self), didMoveToWindow] };
            if self.window().is_some() {
                unsafe { self.becomeFirstResponder(); }
            } else {
                self.ivars().pinch_delta.reset();
                self.ivars().rotation_delta.reset();
                self.ivars().pan_delta.reset();
            }
        }

        #[method(resignFirstResponder)]
        fn resign_first_responder(&self) -> bool {
            self.release_hardware_keys();
            self.set_mouse_captured(false);
            unsafe { msg_send![super(self), resignFirstResponder] }
        }

        #[method(pressesBegan:withEvent:)]
        fn presses_began(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.handle_presses(presses, ElementState::Pressed) {
                let _: () = unsafe { msg_send![super(self), pressesBegan: presses withEvent: event] };
            }
        }

        #[method(pressesEnded:withEvent:)]
        fn presses_ended(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.handle_presses(presses, ElementState::Released) {
                let _: () = unsafe { msg_send![super(self), pressesEnded: presses withEvent: event] };
            }
        }

        #[method(pressesCancelled:withEvent:)]
        fn presses_cancelled(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.handle_presses(presses, ElementState::Released) {
                let _: () = unsafe { msg_send![super(self), pressesCancelled: presses withEvent: event] };
            }
        }

        #[method(hardwareHover:)]
        fn hardware_hover(&self, recognizer: &UIHoverGestureRecognizer) {
            if self.ivars().mouse.captured() { return; }
            let Some(window) = self.window() else { return };
            let at = unsafe { recognizer.locationInView(Some(self)) };
            app_state::handle_nonuser_event(MainThreadMarker::from(self),
                EventWrapper::StaticEvent(Event::WindowEvent { window_id: RootWindowId(window.id()),
                    event: WindowEvent::CursorMoved { device_id: DEVICE_ID,
                        position: PhysicalPosition::new(at.x * self.contentScaleFactor(), at.y * self.contentScaleFactor()) } }));
        }

        #[method(canBecomeFirstResponder)]
        fn can_become_first_responder(&self) -> bool {
            true
        }
    }

    unsafe impl NSObjectProtocol for WinitView {}

    unsafe impl UIGestureRecognizerDelegate for WinitView {
        #[method(gestureRecognizer:shouldRecognizeSimultaneouslyWithGestureRecognizer:)]
        fn should_recognize_simultaneously(&self, _gesture_recognizer: &UIGestureRecognizer, _other_gesture_recognizer: &UIGestureRecognizer) -> bool {
            true
        }
    }

    unsafe impl UITextInputTraits for WinitView {
    }

    unsafe impl UIKeyInput for WinitView {
        #[method(hasText)]
        fn has_text(&self) -> bool {
            true
        }

        #[method(insertText:)]
        fn insert_text(&self, text: &NSString) {
            self.guarded("insert text callback", |view| {
                // Text the input method commits replaces the composition
                // in flight; the game's own commit handling ends its
                // preedit, except for an empty insertion, which needs
                // the word.
                let had_composition = {
                    let mut marked = view.ivars().marked_text.borrow_mut();
                    marked.take().is_some()
                };
                if had_composition {
                    view.ivars().text_selection.set((0, 0));
                    if text.length() == 0 {
                        view.emit_ime(Ime::Preedit(String::new(), None));
                    }
                }
                view.handle_insert_text(text)
            });
        }

        #[method(deleteBackward)]
        fn delete_backward(&self) {
            self.guarded("delete backward callback", |view| {
                // Inside a composition, deletion edits the marked text
                // (and is reported as a preedit), not the field behind
                // it.
                let updated = {
                    let mut marked = view.ivars().marked_text.borrow_mut();
                    marked.as_mut().map(|text| {
                        text.pop();
                        text.clone()
                    })
                };
                match updated {
                    Some(text) if !text.is_empty() => {
                        let end = text.len();
                        view.set_composition(Some(text), Some((end, end)));
                    },
                    Some(_) => view.set_composition(None, None),
                    None => view.handle_delete_backward(),
                }
            });
        }
    }

    unsafe impl UITextInput for WinitView {
        #[method_id(textInRange:)]
        fn text_in_range(&self, range: &UITextRange) -> Option<Retained<NSString>> {
            self.guarded_val("text in range", None, |view| {
                let doc = view.composition_text();
                let (start, end) = text_input::range_offsets(range);
                let lo = text_input::utf16_to_byte(&doc, start.min(end));
                let hi = text_input::utf16_to_byte(&doc, start.max(end));
                Some(NSString::from_str(&doc[lo..hi]))
            })
        }

        #[method(replaceRange:withText:)]
        fn replace_range_with_text(&self, range: &UITextRange, text: &NSString) {
            self.guarded("replace range", |view| {
                let composing = view.ivars().marked_text.borrow().is_some();
                if !composing {
                    // No composition: the document is empty, so a
                    // replacement is plain committed text.
                    if text.length() > 0 {
                        view.handle_insert_text(text);
                    }
                    return;
                }
                let doc = view.composition_text();
                let (start, end) = text_input::range_offsets(range);
                let lo = text_input::utf16_to_byte(&doc, start.min(end));
                let hi = text_input::utf16_to_byte(&doc, start.max(end));
                let text = text.to_string();
                let mut new = String::with_capacity(doc.len() - (hi - lo) + text.len());
                new.push_str(&doc[..lo]);
                new.push_str(&text);
                new.push_str(&doc[hi..]);
                if new.is_empty() {
                    view.set_composition(None, None);
                } else {
                    let cursor = lo + text.len();
                    view.set_composition(Some(new), Some((cursor, cursor)));
                }
            });
        }

        #[method_id(selectedTextRange)]
        fn selected_text_range(&self) -> Option<Retained<UITextRange>> {
            self.guarded_val("selected text range", None, |view| {
                let (start, end) = view.ivars().text_selection.get();
                Some(view.text_range(start, end))
            })
        }

        #[method(setSelectedTextRange:)]
        fn set_selected_text_range(&self, range: Option<&UITextRange>) {
            self.guarded("set selected text range", |view| {
                let len = view.document_len();
                let selection = range.map_or((0, 0), |range| {
                    let (start, end) = text_input::range_offsets(range);
                    (start.clamp(0, len), end.clamp(0, len))
                });
                view.ivars().text_selection.set(selection);
            });
        }

        #[method_id(markedTextRange)]
        fn marked_text_range(&self) -> Option<Retained<UITextRange>> {
            self.guarded_val("marked text range", None, |view| {
                let composing = view.ivars().marked_text.borrow().is_some();
                composing.then(|| view.text_range(0, view.document_len()))
            })
        }

        #[method_id(markedTextStyle)]
        fn marked_text_style(
            &self,
        ) -> Option<Retained<NSDictionary<NSAttributedStringKey, AnyObject>>> {
            None
        }

        #[method(setMarkedTextStyle:)]
        fn set_marked_text_style(
            &self,
            _style: Option<&NSDictionary<NSAttributedStringKey, AnyObject>>,
        ) {
        }

        #[method(setMarkedText:selectedRange:)]
        fn set_marked_text_selected_range(
            &self,
            text: Option<&NSString>,
            range: NSRange,
        ) {
            self.guarded("set marked text", |view| {
                let Some(text) = text.map(ToString::to_string).filter(|text| !text.is_empty())
                else {
                    view.set_composition(None, None);
                    return;
                };
                let start = range.location as isize;
                let end = start + range.length as isize;
                let cursor = (
                    text_input::utf16_to_byte(&text, start),
                    text_input::utf16_to_byte(&text, end),
                );
                view.set_composition(Some(text), Some(cursor));
            });
        }

        #[method(unmarkText)]
        fn unmark_text(&self) {
            self.guarded("unmark text", |view| view.commit_composition());
        }

        #[method_id(beginningOfDocument)]
        fn beginning_of_document(&self) -> Retained<UITextPosition> {
            self.guarded_val(
                "beginning of document",
                unsafe { Retained::cast(WinitTextPosition::new(0)) },
                |view| view.text_position(0),
            )
        }

        #[method_id(endOfDocument)]
        fn end_of_document(&self) -> Retained<UITextPosition> {
            self.guarded_val(
                "end of document",
                unsafe { Retained::cast(WinitTextPosition::new(0)) },
                |view| view.text_position(view.document_len()),
            )
        }

        #[method_id(textRangeFromPosition:toPosition:)]
        fn text_range_from_position_to_position(
            &self,
            from: &UITextPosition,
            to: &UITextPosition,
        ) -> Option<Retained<UITextRange>> {
            self.guarded_val("text range from positions", None, |view| {
                Some(view.text_range(
                    text_input::position_offset(from),
                    text_input::position_offset(to),
                ))
            })
        }

        #[method_id(positionFromPosition:offset:)]
        fn position_from_position_offset(
            &self,
            position: &UITextPosition,
            offset: isize,
        ) -> Option<Retained<UITextPosition>> {
            self.guarded_val("position from position", None, |view| {
                Some(view.text_position(text_input::position_offset(position) + offset))
            })
        }

        #[method_id(positionFromPosition:inDirection:offset:)]
        fn position_from_position_in_direction_offset(
            &self,
            position: &UITextPosition,
            direction: UITextLayoutDirection,
            offset: isize,
        ) -> Option<Retained<UITextPosition>> {
            self.guarded_val("position in direction", None, |view| {
                let delta = match direction {
                    UITextLayoutDirection::Right => offset,
                    UITextLayoutDirection::Left => -offset,
                    _ => 0,
                };
                Some(view.text_position(text_input::position_offset(position) + delta))
            })
        }

        #[method(comparePosition:toPosition:)]
        fn compare_position_to_position(
            &self,
            position: &UITextPosition,
            other: &UITextPosition,
        ) -> NSComparisonResult {
            self.guarded_val(
                "compare position",
                std::cmp::Ordering::Equal.into(),
                |_view| {
                    text_input::position_offset(position)
                        .cmp(&text_input::position_offset(other))
                        .into()
                },
            )
        }

        #[method(offsetFromPosition:toPosition:)]
        fn offset_from_position_to_position(
            &self,
            from: &UITextPosition,
            to: &UITextPosition,
        ) -> isize {
            self.guarded_val("offset from position", 0, |_view| {
                text_input::position_offset(to) - text_input::position_offset(from)
            })
        }

        #[method_id(inputDelegate)]
        fn input_delegate(&self) -> Option<Retained<ProtocolObject<dyn UITextInputDelegate>>> {
            self.guarded_val("input delegate", None, |view| {
                let delegate = view.ivars().input_delegate.borrow();
                delegate.as_ref().and_then(|delegate| {
                    let ptr = &**delegate as *const ProtocolObject<dyn UITextInputDelegate>;
                    // SAFETY: The stored delegate is alive; this balances
                    // the retain the getter's return semantics require. A
                    // failed retain reads as no delegate, never a panic.
                    unsafe { Retained::retain(ptr as *mut _) }
                })
            })
        }

        #[method(setInputDelegate:)]
        fn set_input_delegate(
            &self,
            delegate: Option<&ProtocolObject<dyn UITextInputDelegate>>,
        ) {
            self.guarded("set input delegate", |view| {
                *view.ivars().input_delegate.borrow_mut() = delegate.and_then(|delegate| {
                    // SAFETY: The delegate is alive for the input
                    // session; retaining it for the view's lifetime is
                    // the conservative reading of the protocol's
                    // `assign` property. A failed retain stores nothing.
                    let ptr = delegate as *const ProtocolObject<dyn UITextInputDelegate>;
                    unsafe { Retained::retain(ptr as *mut _) }
                });
            });
        }

        #[method_id(tokenizer)]
        fn tokenizer(&self) -> Retained<ProtocolObject<dyn UITextInputTokenizer>> {
            let cached = self.guarded_val("tokenizer", None, |view| {
                let cached = view.ivars().text_tokenizer.borrow();
                cached.as_ref().and_then(|tokenizer| {
                    let ptr = &**tokenizer as *const ProtocolObject<dyn UITextInputTokenizer>;
                    // SAFETY: The cached tokenizer is alive; this
                    // balances the retain the getter's return semantics
                    // require. A failed retain reads as uncached.
                    unsafe { Retained::retain(ptr as *mut _) }
                })
            });
            match cached {
                Some(tokenizer) => tokenizer,
                None => {
                    let tokenizer = ProtocolObject::from_retained(WinitTextTokenizer::new());
                    let ptr = &*tokenizer as *const ProtocolObject<dyn UITextInputTokenizer>;
                    // SAFETY: The tokenizer was just created and is
                    // alive. Caching is best-effort: a failed retain
                    // just means the next call builds another.
                    if let Some(cached) = unsafe { Retained::retain(ptr as *mut _) } {
                        self.guarded("cache tokenizer", |view| {
                            *view.ivars().text_tokenizer.borrow_mut() = Some(cached);
                        });
                    }
                    tokenizer
                },
            }
        }

        #[method_id(positionWithinRange:farthestInDirection:)]
        fn position_within_range_farthest_in_direction(
            &self,
            range: &UITextRange,
            direction: UITextLayoutDirection,
        ) -> Option<Retained<UITextPosition>> {
            self.guarded_val("position within range", None, |view| {
                let (start, end) = text_input::range_offsets(range);
                let offset = match direction {
                    UITextLayoutDirection::Left | UITextLayoutDirection::Up => start,
                    _ => end,
                };
                Some(view.text_position(offset))
            })
        }

        #[method_id(characterRangeByExtendingPosition:inDirection:)]
        fn character_range_by_extending_position_in_direction(
            &self,
            position: &UITextPosition,
            direction: UITextLayoutDirection,
        ) -> Option<Retained<UITextRange>> {
            self.guarded_val("character range by extending", None, |view| {
                let doc = view.composition_text();
                let at = text_input::utf16_to_byte(&doc, text_input::position_offset(position));
                let (lo, hi) = match direction {
                    UITextLayoutDirection::Right => {
                        let next = doc[at..].chars().next().map_or(at, |c| at + c.len_utf8());
                        (at, next)
                    },
                    UITextLayoutDirection::Left => {
                        let prev =
                            doc[..at].chars().next_back().map_or(at, |c| at - c.len_utf8());
                        (prev, at)
                    },
                    _ => (at, at),
                };
                Some(view.text_range(
                    text_input::byte_to_utf16(&doc, lo),
                    text_input::byte_to_utf16(&doc, hi),
                ))
            })
        }

        #[method(firstRectForRange:)]
        fn first_rect_for_range(&self, _range: &UITextRange) -> CGRect {
            // The game reports its caret through `set_ime_cursor_area`,
            // which iOS ignores; anchor the candidate window at the
            // view's top-left rather than nowhere.
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 20.0))
        }

        #[method(caretRectForPosition:)]
        fn caret_rect_for_position(&self, _position: &UITextPosition) -> CGRect {
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 20.0))
        }

        #[method_id(selectionRectsForRange:)]
        fn selection_rects_for_range(
            &self,
            _range: &UITextRange,
        ) -> Retained<NSArray<UITextSelectionRect>> {
            NSArray::new()
        }

        #[method_id(closestPositionToPoint:)]
        fn closest_position_to_point(
            &self,
            _point: CGPoint,
        ) -> Option<Retained<UITextPosition>> {
            self.guarded_val("closest position to point", None, |view| {
                Some(view.text_position(view.document_len()))
            })
        }

        #[method_id(closestPositionToPoint:withinRange:)]
        fn closest_position_to_point_within_range(
            &self,
            _point: CGPoint,
            range: &UITextRange,
        ) -> Option<Retained<UITextPosition>> {
            self.guarded_val("closest position within range", None, |view| {
                let (_, end) = text_input::range_offsets(range);
                Some(view.text_position(end))
            })
        }

        #[method_id(characterRangeAtPoint:)]
        fn character_range_at_point(&self, _point: CGPoint) -> Option<Retained<UITextRange>> {
            self.guarded_val("character range at point", None, |view| {
                let len = view.document_len();
                Some(view.text_range(len, len))
            })
        }

        #[method(shouldChangeTextInRange:replacementText:)]
        fn should_change_text_in_range_replacement_text(
            &self,
            _range: &UITextRange,
            _text: &NSString,
        ) -> bool {
            true
        }
    }
);

impl WinitView {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        window_attributes: &WindowAttributes,
        frame: CGRect,
    ) -> Retained<Self> {
        let this = mtm.alloc().set_ivars(WinitViewState {
            pinch_gesture_recognizer: RefCell::new(None),
            doubletap_gesture_recognizer: RefCell::new(None),
            rotation_gesture_recognizer: RefCell::new(None),
            pan_gesture_recognizer: RefCell::new(None),

            rotation_delta: GestureDelta::default(),
            pinch_delta: GestureDelta::default(),
            pan_delta: PanDelta::default(),
            ime_allowed: Cell::new(false),
            hidden_input: unsafe { UIView::new(mtm) },
            marked_text: RefCell::new(None),
            text_selection: Cell::new((0, 0)),
            input_delegate: RefCell::new(None),
            text_tokenizer: RefCell::new(None),
            held_keys: RefCell::new(HashMap::new()),
            mouse: super::hardware_mouse::Mouse::default(),
        });
        let this: Retained<Self> = unsafe { msg_send_id![super(this), initWithFrame: frame] };

        this.setMultipleTouchEnabled(true);
        let hover = unsafe {
            UIHoverGestureRecognizer::initWithTarget_action(
                mtm.alloc(),
                Some(&*this),
                Some(sel!(hardwareHover:)),
            )
        };
        this.addGestureRecognizer(&hover);

        if let Some(scale_factor) = window_attributes.platform_specific.scale_factor {
            this.setContentScaleFactor(scale_factor as _);
        }

        this
    }

    fn window(&self) -> Option<Retained<WinitUIWindow>> {
        // UIKit may call the view while it is detached or between windows.
        let window = (**self).window()?;
        if !window.isKindOfClass(WinitUIWindow::class()) {
            return None;
        }
        // SAFETY: isKindOfClass proved the runtime class is WinitUIWindow.
        Some(unsafe { Retained::cast(window) })
    }

    pub(crate) fn recognize_pinch_gesture(&self, should_recognize: bool) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().pinch_gesture_recognizer.borrow().is_none() {
                let pinch = unsafe {
                    UIPinchGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(pinchGesture:)),
                    )
                };
                pinch.setDelegate(Some(ProtocolObject::from_ref(self)));
                self.addGestureRecognizer(&pinch);
                self.ivars().pinch_gesture_recognizer.replace(Some(pinch));
            }
        } else if let Some(recognizer) = self.ivars().pinch_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    pub(crate) fn recognize_pan_gesture(
        &self,
        should_recognize: bool,
        minimum_number_of_touches: u8,
        maximum_number_of_touches: u8,
    ) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().pan_gesture_recognizer.borrow().is_none() {
                let pan = unsafe {
                    UIPanGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(panGesture:)),
                    )
                };
                pan.setDelegate(Some(ProtocolObject::from_ref(self)));
                pan.setMinimumNumberOfTouches(minimum_number_of_touches as _);
                pan.setMaximumNumberOfTouches(maximum_number_of_touches as _);
                self.addGestureRecognizer(&pan);
                self.ivars().pan_gesture_recognizer.replace(Some(pan));
            }
        } else if let Some(recognizer) = self.ivars().pan_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    pub(crate) fn recognize_doubletap_gesture(&self, should_recognize: bool) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().doubletap_gesture_recognizer.borrow().is_none() {
                let tap = unsafe {
                    UITapGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(doubleTapGesture:)),
                    )
                };
                tap.setDelegate(Some(ProtocolObject::from_ref(self)));
                tap.setNumberOfTapsRequired(2);
                tap.setNumberOfTouchesRequired(1);
                self.addGestureRecognizer(&tap);
                self.ivars().doubletap_gesture_recognizer.replace(Some(tap));
            }
        } else if let Some(recognizer) = self.ivars().doubletap_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    pub(crate) fn recognize_rotation_gesture(&self, should_recognize: bool) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().rotation_gesture_recognizer.borrow().is_none() {
                let rotation = unsafe {
                    UIRotationGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(rotationGesture:)),
                    )
                };
                rotation.setDelegate(Some(ProtocolObject::from_ref(self)));
                self.addGestureRecognizer(&rotation);
                self.ivars()
                    .rotation_gesture_recognizer
                    .replace(Some(rotation));
            }
        } else if let Some(recognizer) = self.ivars().rotation_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    fn handle_touches(&self, touches: &NSSet<UITouch>) {
        let Some(window) = self.window() else { return };
        let mut touch_events = Vec::new();
        let os_supports_force = app_state::os_capabilities().force_touch;
        for touch in touches {
            // Hover, direct touches and trackpad clicks share the render-view origin.
            let logical_location = touch.locationInView(Some(self));
            let touch_type = touch.r#type();
            if touch_type == UITouchType::IndirectPointer && self.ivars().mouse.captured() {
                continue;
            }
            let force = if os_supports_force {
                let trait_collection = self.traitCollection();
                let touch_capability = trait_collection.forceTouchCapability();
                // Both the OS _and_ the device need to be checked for force touch support.
                if touch_capability == UIForceTouchCapability::Available
                    || touch_type == UITouchType::Pencil
                {
                    let force = touch.force();
                    let max_possible_force = touch.maximumPossibleForce();
                    let altitude_angle: Option<f64> = if touch_type == UITouchType::Pencil {
                        let angle = touch.altitudeAngle();
                        Some(angle as _)
                    } else {
                        None
                    };
                    Some(Force::Calibrated {
                        force: force as _,
                        max_possible_force: max_possible_force as _,
                        altitude_angle,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let touch_id = touch as *const UITouch as u64;
            let phase = touch.phase();
            let phase = match phase {
                UITouchPhase::Began => TouchPhase::Started,
                UITouchPhase::Moved => TouchPhase::Moved,
                // 2 is UITouchPhase::Stationary and is not expected here
                UITouchPhase::Ended => TouchPhase::Ended,
                UITouchPhase::Cancelled => TouchPhase::Cancelled,
                _ => panic!("unexpected touch phase: {phase:?}"),
            };

            let physical_location = {
                let scale_factor = self.contentScaleFactor();
                PhysicalPosition::from_logical::<(f64, f64), f64>(
                    (logical_location.x as _, logical_location.y as _),
                    scale_factor as f64,
                )
            };
            if touch_type == UITouchType::IndirectPointer {
                touch_events.push(EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::CursorMoved {
                        device_id: DEVICE_ID,
                        position: physical_location,
                    },
                }));
                if matches!(
                    phase,
                    TouchPhase::Started | TouchPhase::Ended | TouchPhase::Cancelled
                ) {
                    touch_events.push(EventWrapper::StaticEvent(Event::WindowEvent {
                        window_id: RootWindowId(window.id()),
                        event: WindowEvent::MouseInput {
                            device_id: DEVICE_ID,
                            button: crate::event::MouseButton::Left,
                            state: if phase == TouchPhase::Started {
                                ElementState::Pressed
                            } else {
                                ElementState::Released
                            },
                        },
                    }));
                }
                continue;
            }
            touch_events.push(EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::Touch(Touch {
                    device_id: DEVICE_ID,
                    id: touch_id,
                    location: physical_location,
                    force,
                    phase,
                }),
            }));
        }
        let mtm = MainThreadMarker::new().unwrap();
        app_state::handle_nonuser_events(mtm, touch_events);
    }

    pub(crate) fn set_mouse_captured(&self, captured: bool) {
        self.ivars().mouse.capture(captured);
        self.update_mice();
    }

    pub(crate) fn update_mice(&self) {
        if let Some(window) = self.window() {
            self.ivars().mouse.update(RootWindowId(window.id()));
        }
    }

    pub(crate) fn set_ime_allowed(&self, allowed: bool) {
        self.ivars().ime_allowed.set(allowed);
        unsafe {
            self.reloadInputViews();
            self.becomeFirstResponder();
        }
    }

    fn emit_hardware_key(&self, event: KeyEvent) {
        let Some(window) = self.window() else { return };
        app_state::handle_nonuser_event(
            MainThreadMarker::from(self),
            EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::KeyboardInput {
                    device_id: DEVICE_ID,
                    event,
                    is_synthetic: false,
                },
            }),
        );
    }

    pub(super) fn release_hardware_keys(&self) {
        let held = std::mem::take(&mut *self.ivars().held_keys.borrow_mut());
        for (_, mut event) in held {
            event.state = ElementState::Released;
            event.text = None;
            event.repeat = false;
            self.emit_hardware_key(event);
        }
        if let Some(window) = self.window() {
            app_state::handle_nonuser_event(
                MainThreadMarker::from(self),
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::ModifiersChanged(ModifiersState::empty().into()),
                }),
            );
        }
    }

    fn handle_presses(&self, presses: &NSSet<UIPress>, state: ElementState) -> bool {
        let mut handled = false;
        for press in presses {
            // UIKey is present only for keyboard presses (iOS 13.4+, app minimum is 16).
            let Some(key) = (unsafe { press.key(MainThreadMarker::from(self)) }) else {
                continue;
            };
            handled = true;
            let usage = unsafe { key.keyCode() }.0 as usize;
            let physical_key = super::hardware_keyboard::physical_key(usage);
            let flags = unsafe { key.modifierFlags() }.0;
            let mut modifiers = ModifiersState::empty();
            modifiers.set(ModifiersState::SHIFT, flags & (1 << 17) != 0);
            modifiers.set(ModifiersState::CONTROL, flags & (1 << 18) != 0);
            modifiers.set(ModifiersState::ALT, flags & (1 << 19) != 0);
            modifiers.set(ModifiersState::SUPER, flags & (1 << 20) != 0);
            if let Some(window) = self.window() {
                app_state::handle_nonuser_event(
                    MainThreadMarker::from(self),
                    EventWrapper::StaticEvent(Event::WindowEvent {
                        window_id: RootWindowId(window.id()),
                        event: WindowEvent::ModifiersChanged(modifiers.into()),
                    }),
                );
            }
            let text = unsafe { key.characters() }.to_string();
            let logical_key = super::hardware_keyboard::logical_key(physical_key, &text);
            let event_text = if state == ElementState::Pressed {
                super::hardware_keyboard::key_text(&logical_key, &text)
            } else {
                None
            };
            let event = KeyEvent {
                physical_key,
                logical_key,
                text: event_text,
                location: super::hardware_keyboard::location(physical_key),
                state,
                repeat: state == ElementState::Pressed
                    && self.ivars().held_keys.borrow().contains_key(&usage),
                platform_specific: KeyEventExtra {},
            };
            if state == ElementState::Pressed {
                self.ivars()
                    .held_keys
                    .borrow_mut()
                    .insert(usage, event.clone());
            } else {
                self.ivars().held_keys.borrow_mut().remove(&usage);
            }
            self.emit_hardware_key(event);
        }
        handled
    }

    /// Run `f` with panics caught. The game receives text events
    /// synchronously inside these deliveries, so a panic anywhere in
    /// the text-input path — this backend's methods, or the game's
    /// event handler — would otherwise unwind into UIKit and abort
    /// the game. The panic's message is appended to
    /// `horizon-text-input-panic.txt` in Documents, where the Files
    /// app can reach it, and the input is dropped.
    fn guarded(&self, what: &str, f: impl FnOnce(&Self)) {
        self.guarded_val(what, (), |view| f(view));
    }

    /// Run `f` with panics caught, returning its value, or `default`
    /// when it panicked (reported the same way as [`Self::guarded`]).
    /// Every `UITextInput` callback goes through here: UIKit calls
    /// them back while a delivery is in flight — asking for the
    /// marked range or the text in a range as the responder resigns
    /// on Enter, for one — and a re-entrant borrow or any other
    /// panic in one of them must not abort the game either.
    fn guarded_val<T>(&self, what: &str, default: T, f: impl FnOnce(&Self) -> T) -> T {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self))) {
            Ok(value) => value,
            Err(payload) => {
                Self::report_panic(what, &payload);
                default
            }
        }
    }

    fn report_panic(what: &str, payload: &(dyn std::any::Any + Send)) {
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        let path = std::env::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("Documents")
            .join("horizon-text-input-panic.txt");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = file.write_all(format!("{stamp} {what}: {message}\n").as_bytes());
        }
    }

    /// Send an `Ime` event to the game.
    fn emit_ime(&self, ime: Ime) {
        let Some(window) = self.window() else { return };
        let window_id = RootWindowId(window.id());
        self.guarded("ime event", |view| {
            app_state::handle_nonuser_event(
                MainThreadMarker::from(view),
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id,
                    event: WindowEvent::Ime(ime.clone()),
                }),
            );
        });
    }

    /// The composition (marked) text, which is the view's whole
    /// document: committed text is forwarded to the game at once and
    /// never stored here.
    fn composition_text(&self) -> String {
        self.ivars()
            .marked_text
            .borrow()
            .clone()
            .unwrap_or_default()
    }

    /// The document's length in UTF-16 code units, the unit UIKit
    /// offsets use.
    fn document_len(&self) -> isize {
        text_input::utf16_len(&self.composition_text())
    }

    fn text_position(&self, offset: isize) -> Retained<UITextPosition> {
        let offset = offset.clamp(0, self.document_len());
        unsafe { Retained::cast(WinitTextPosition::new(offset)) }
    }

    fn text_range(&self, start: isize, end: isize) -> Retained<UITextRange> {
        unsafe { Retained::cast(WinitTextRange::new(start, end)) }
    }

    /// Replace the composition and tell the game, as `Ime::Preedit`
    /// with the selection as a byte range in the text. `None` ends the
    /// composition without committing it.
    fn set_composition(&self, text: Option<String>, cursor: Option<(usize, usize)>) {
        let had = self.ivars().marked_text.borrow().is_some();
        *self.ivars().marked_text.borrow_mut() = text.clone();
        match text {
            Some(text) => {
                let cursor = cursor.unwrap_or((text.len(), text.len()));
                let selection = (
                    text_input::byte_to_utf16(&text, cursor.0),
                    text_input::byte_to_utf16(&text, cursor.1),
                );
                self.ivars().text_selection.set(selection);
                self.emit_ime(Ime::Preedit(text, Some(cursor)));
            }
            None => {
                self.ivars().text_selection.set((0, 0));
                if had {
                    self.emit_ime(Ime::Preedit(String::new(), None));
                }
            }
        }
    }

    /// Commit the composition, if any: the game receives its text as
    /// `Ime::Commit`, which also ends its preedit display.
    fn commit_composition(&self) {
        let text = self.ivars().marked_text.borrow_mut().take();
        self.ivars().text_selection.set((0, 0));
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            self.emit_ime(Ime::Commit(text));
        }
    }

    fn handle_insert_text(&self, text: &NSString) {
        let Some(window) = self.window() else { return };
        let window_id = RootWindowId(window.id());
        let text = text.to_string();
        if let Some(committed) = super::hardware_keyboard::multiline_commit(&text) {
            if self.ivars().ime_allowed.get() {
                self.emit_ime(Ime::Commit(committed));
            }
            return;
        }
        let events: Vec<EventWrapper> = super::hardware_keyboard::insert_text_keys(&text)
            .into_iter()
            .flat_map(|(physical_key, logical_key)| {
                let text = match &logical_key {
                    Key::Character(text) => Some(text.clone()),
                    _ => None,
                };
                [ElementState::Pressed, ElementState::Released].map(|state| {
                    EventWrapper::StaticEvent(Event::WindowEvent {
                        window_id,
                        event: WindowEvent::KeyboardInput {
                            event: KeyEvent {
                                text: if state == ElementState::Pressed {
                                    text.clone()
                                } else {
                                    None
                                },
                                state,
                                location: KeyLocation::Standard,
                                repeat: false,
                                logical_key: logical_key.clone(),
                                physical_key,
                                platform_specific: KeyEventExtra {},
                            },
                            is_synthetic: false,
                            device_id: DEVICE_ID,
                        },
                    })
                })
            })
            .collect();
        self.guarded("insert text", |view| {
            app_state::handle_nonuser_events(MainThreadMarker::from(view), events);
        });
    }

    fn handle_delete_backward(&self) {
        let Some(window) = self.window() else { return };
        let window_id = RootWindowId(window.id());
        let events = [ElementState::Pressed, ElementState::Released].map(|state| {
            EventWrapper::StaticEvent(Event::WindowEvent {
                window_id,
                event: WindowEvent::KeyboardInput {
                    device_id: DEVICE_ID,
                    event: KeyEvent {
                        state,
                        logical_key: Key::Named(NamedKey::Backspace),
                        physical_key: PhysicalKey::Code(KeyCode::Backspace),
                        platform_specific: KeyEventExtra {},
                        repeat: false,
                        location: KeyLocation::Standard,
                        text: None,
                    },
                    is_synthetic: false,
                },
            })
        });
        self.guarded("delete backward", |view| {
            app_state::handle_nonuser_events(MainThreadMarker::from(view), events);
        });
    }
}
