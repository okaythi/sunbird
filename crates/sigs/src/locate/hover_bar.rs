//! The message hover quick-action bar (`More` button closure, native icon
//! button builder, bar child appender, and `MessagesMsg` event dispatcher).

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
      Step,
      Value,
   },
};

/// Addresses and `MessagesMsg` layout needed to insert native icon buttons
/// into Discord's message hover bar and intercept clicks on them.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct HoverBar {
   /// The `when(show_more, |bar| ...)` closure that appends the `...` button.
   pub more_button:          usize,
   /// Non-danger hover button builder:
   /// `fn(ctx, id_ptr, id_len, icon_u16, label_smol_str, action_u8) -> *mut Node`.
   pub make_button:          usize,
   /// Appends a built hover button node onto the bar node:
   /// `fn(bar, button) -> bar`.
   pub push_child:           usize,
   /// Dispatches an `Arc<dyn Any>` to a `MessagesMsg` handler:
   /// `fn(handler, msg_arc, window, app)`.
   pub dispatch_msg:         usize,
   /// Downcasts `&Arc<dyn Any>` to `Option<&MessagesMsg>`:
   /// `fn(msg_arc) -> *const u8`.
   pub downcast_msg:         usize,
   /// Outer `MessagesMsg` enum discriminant for hover-bar events.
   pub outer_tag:            u64,
   /// Inner discriminant of the direct-click hover action variant.
   pub click_tag:            u64,
   /// Inner discriminant of the bounds-click hover action variant.
   pub bounds_click_tag:     u64,
   /// Byte offset of `message_id: u64` inside both hover-action variants.
   pub msg_id_offset:        usize,
   /// Byte offset of `action: u8` inside the direct-click variant.
   pub click_action_offset:  usize,
   /// Byte offset of `action: u8` inside the bounds-click variant.
   pub bounds_action_offset: usize,
}

/// Bit 63 marks the inner discriminants of `MessagesMsg`'s nested action enum.
const INNER_TAG_BIT: u64 = 1 << 63;

/// Locates the message hover bar's builder, `More` button closure, child
/// appender, and `MessagesMsg` click dispatcher.
pub fn hover_bar(ix: &Index<'_>) -> Found<HoverBar> {
   if !matches!(ix.isa, Isa::X86_64 { .. }) {
      return Err("hover bar locator is x86-64 only".to_owned());
   }

   let pairs = ix
      .literal(b"bar-text-{}-{}")
      .iter()
      .filter_map(|candidate| {
         let wrapper = candidate
            .callers()
            .filter(|caller| caller.size() <= 0x100 && caller.callers().iter().count() >= 4)
            .one("hover bar button wrapper")
            .ok()?;
         Some((*candidate, wrapper))
      })
      .collect::<Vec<_>>();
   let [(inner, make_button)] = pairs.as_slice() else {
      return Err(format!("hover bar button inner/wrapper pairs: {}", pairs.len()));
   };
   let (inner, make_button) = (*inner, *make_button);

   let more_button = make_button
      .callers()
      .filter(|caller| loads_literal(ix, caller, b"MORE") && loads_literal(ix, caller, b"more"))
      .one("hover bar more button")?;

   let push_child = push_child_of(&more_button, make_button.start)?;

   let expect_msg = ix
      .literal(b"discord_desktop_app_api::ui::view_tree::message_row::MessagesMsg")
      .one("MessagesMsg expect")?;
   let downcast_msg = expect_msg
      .steps()
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Call(callee) => Some(callee),
            _ => None,
         }
      })
      .ok_or("MessagesMsg expect calls no downcast")?;
   let dispatch_msg = expect_msg
      .callers()
      .one("MessagesMsg dispatcher")?
      .start;

   let (outer_tag, click_tag, msg_id_offset, click_action_offset) =
      decode_click_event(&inner.steps())
         .ok_or("hover bar button inner stores no MessagesMsg click event")?;

   let (bounds_click_tag, bounds_action_offset) = decode_bounds_event(ix, &inner, outer_tag)
      .ok_or("hover bar button inner attaches no bounds click handler")?;

   Ok(HoverBar {
      more_button: more_button.start,
      make_button: make_button.start,
      push_child,
      dispatch_msg,
      downcast_msg,
      outer_tag,
      click_tag,
      bounds_click_tag,
      msg_id_offset,
      click_action_offset,
      bounds_action_offset,
   })
}

fn loads_literal(ix: &Index<'_>, func: &Func<'_>, literal: &[u8]) -> bool {
   func
      .loads()
      .into_iter()
      .any(|target| ix.image.read(target, literal.len()) == Some(literal))
}

/// The external tail jump or call right after `make_button` inside
/// `more_button`, which appends the built node onto the bar.
fn push_child_of(more_button: &Func<'_>, make_button: usize) -> Found<usize> {
   let steps = more_button.steps();
   let built = steps
      .iter()
      .position(|step| step.op == Op::Call(make_button))
      .ok_or("more button does not call make_button")?;
   steps[built + 1..]
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Jump(target) | Op::Call(target)
               if !(more_button.start..more_button.end).contains(&target) =>
            {
               Some(target)
            },
            _ => None,
         }
      })
      .ok_or_else(|| "more button has no child appender call".to_owned())
}

/// Decodes `(outer_tag, inner_tag, msg_id_offset, action_offset)` from a
/// sequence that builds a `MessagesMsg` hover-action variant on the stack.
fn decode_click_event(steps: &[Step]) -> Option<(u64, u64, usize, usize)> {
   const WINDOW: usize = 16;
   for (at, step) in steps.iter().enumerate() {
      let Op::Imm { reg, value } = step.op else {
         continue;
      };
      if value & INNER_TAG_BIT == 0 || value == INNER_TAG_BIT {
         continue;
      }
      let start = at.saturating_sub(4);
      let end = (at + WINDOW).min(steps.len());
      let slice = &steps[start..end];
      let Some(base) = slice.iter().find_map(|s| {
         match s.op {
            Op::Store {
               base,
               offset: 8,
               size: 8,
               value: Value::Reg(src),
            } if src == reg => Some(base),
            _ => None,
         }
      }) else {
         continue;
      };
      let Some(outer) = slice.iter().find_map(|s| {
         match s.op {
            Op::Store {
               base: b,
               offset: 0,
               size: 8,
               value: Value::Imm(tag),
            } if b == base && tag != 0 => Some(tag),
            _ => None,
         }
      }) else {
         continue;
      };
      let Some(msg_id_offset) = slice.iter().find_map(|s| {
         match s.op {
            Op::Store {
               base: b,
               offset,
               size: 8,
               value: Value::Reg(_),
            } if b == base && offset >= 0x10 => usize::try_from(offset).ok(),
            _ => None,
         }
      }) else {
         continue;
      };
      let Some(action_offset) = slice.iter().find_map(|s| {
         match s.op {
            Op::Store {
               base: b,
               offset,
               size: 1,
               value: Value::Reg(_),
            } if b == base && offset >= 0x10 => usize::try_from(offset).ok(),
            _ => None,
         }
      }) else {
         continue;
      };
      return Some((outer, value, msg_id_offset, action_offset));
   }
   None
}

/// Finds the hover button's bounds-click callback through its `RcFnVtbl`
/// loaded inside one of `inner`'s small callees, and decodes its inner tag
/// and action byte offset.
fn decode_bounds_event(ix: &Index<'_>, inner: &Func<'_>, outer_tag: u64) -> Option<(u64, usize)> {
   const CALL_SLOTS: [usize; 2] = [0x20, 0x28];
   for callee_addr in inner.calls() {
      let Some(callee) = ix.function(callee_addr) else {
         continue;
      };
      if callee.size() > 0x200 {
         continue;
      }
      for vtable in callee.loads() {
         for slot in CALL_SLOTS {
            let Some(cb_addr) = ix.image.read_usize(vtable + slot) else {
               continue;
            };
            if !ix.image.is_code(cb_addr) {
               continue;
            }
            let Some(cb) = ix.function(cb_addr) else {
               continue;
            };
            if cb.size() > 0x200 {
               continue;
            }
            if let Some((outer, tag, _mid, act_off)) = decode_click_event(&cb.steps())
               && outer == outer_tag
            {
               return Some((tag, act_off));
            }
         }
      }
   }
   None
}
