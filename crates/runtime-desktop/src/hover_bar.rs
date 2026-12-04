//! Native message hover quick-action bar buttons (`ui.add-message-hover-action`)
//! for Desktop Phoenix.
//!
//! Hooks the hover bar's `More` button closure so registered plugin buttons are
//! built with Discord's own icon button builder and appended right before `...`,
//! and hooks the `MessagesMsg` dispatcher to intercept clicks tagged with our
//! reserved action bytes (`0xF0..=0xFE`).

use std::{
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   sync::{
      LazyLock,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   IconSpec,
   UiRefusal,
   WasmAction,
};

use crate::{
   cache::{
      BoundedCache,
      batch,
   },
   context_menu,
   gpui,
};

/// Action tag bytes reserved for Sunbird hover buttons (`0xF0..=0xFE`).
/// Discord's own hover-bar action enum uses `0..=15`.
const TAG_BASE: u8 = 0xF0;
const MAX_BUTTONS: usize = 15;
const MAX_VIS_ENTRIES: usize = 1024;
/// Suppresses a duplicate click if both the bounds-click and direct-click
/// variants fire from one user press.
const CLICK_DEDUP: Duration = Duration::from_millis(50);

/// Inline 24-byte `SmolStr` (`bytes[0] = len <= 23`, `bytes[1..=len] = utf8`).
/// Inline values have a no-op `Drop` and plain memcpy `Clone`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct SmolStr([u8; 24]);

impl SmolStr {
   fn from_str(text: &str) -> Self {
      let mut end = text.len().min(23);
      while !text.is_char_boundary(end) {
         end -= 1;
      }
      let mut bytes = [0u8; 24];
      bytes[0] = u8::try_from(end).unwrap_or(0);
      bytes[1..=end].copy_from_slice(&text.as_bytes()[..end]);
      Self(bytes)
   }
}

type MoreButtonFn =
   unsafe extern "C" fn(bar: *mut c_void, show_more: *const u8, ctx: *const *const c_void) -> *mut c_void;
type MakeButtonFn = unsafe extern "C" fn(
   ctx: *const *const c_void,
   id: *const u8,
   id_len: usize,
   icon: u32,
   label: *const SmolStr,
   action_tag: u8,
) -> *mut c_void;
type PushChildFn = unsafe extern "C" fn(bar: *mut c_void, button: *mut c_void) -> *mut c_void;
type DispatchMsgFn = unsafe extern "C" fn(
   handler: *const c_void,
   msg_arc: *const c_void,
   window: *mut c_void,
   app: *mut c_void,
);
type DowncastMsgFn = unsafe extern "C" fn(msg_arc: *const c_void) -> *const u8;

struct HoverSymbols {
   orig_more:            MoreButtonFn,
   make_button:          MakeButtonFn,
   push_child:           PushChildFn,
   orig_dispatch:        DispatchMsgFn,
   downcast_msg:         DowncastMsgFn,
   outer_tag:            u64,
   click_tag:            u64,
   bounds_click_tag:     u64,
   msg_id_offset:        usize,
   click_action_offset:  usize,
   bounds_action_offset: usize,
}

// SAFETY: function pointers and plain integer offsets/tags into the target image.
unsafe impl Send for HoverSymbols {}
unsafe impl Sync for HoverSymbols {}

#[derive(Clone)]
struct HoverButton {
   id:          u64,
   slot:        u8,
   tag:         u8,
   element_id:  &'static str,
   label:       SmolStr,
   icon:        u16,
   priority:    i32,
   conditional: bool,
}

static SYMS: OnceLock<HoverSymbols> = OnceLock::new();
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static BUTTONS: RwLock<Vec<HoverButton>> = RwLock::new(Vec::new());
/// Per-message `(evaluated_mask, visible_mask)` indexed by `HoverButton::slot`.
static VIS_CACHE: LazyLock<RwLock<BoundedCache<(u16, u16)>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_VIS_ENTRIES)));
static VIS_TX: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
static CLICK_TX: OnceLock<mpsc::Sender<(u64, u64)>> = OnceLock::new();

/// Whether hover-bar buttons are supported on this build.
pub fn ready() -> bool {
   SYMS.get().is_some()
}

/// Whether any hover-bar button is currently registered.
pub fn active() -> bool {
   ACTIVE_COUNT.load(Ordering::Relaxed) > 0
}

/// Locates and hooks the message hover bar from [`crate::prepare`].
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !crate::X86_CODE {
      return;
   }
   let found = match crate::located::HOVER_BAR.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop hover bar: {err}, skipping");
         return;
      },
   };

   // SAFETY: runs from `prepare` before Discord's threads execute; detours
   // match the x86-64 System V signatures verified by `locate::hover_bar`.
   let Some(orig_more) = (unsafe {
      crate::hook::<MoreButtonFn>(
         image,
         found.more_button,
         more_button_detour as *const () as usize,
         "desktop hover bar: more button hook failed",
      )
   }) else {
      return;
   };
   let Some(orig_dispatch) = (unsafe {
      crate::hook::<DispatchMsgFn>(
         image,
         found.dispatch_msg,
         dispatch_msg_detour as *const () as usize,
         "desktop hover bar: MessagesMsg dispatch hook failed",
      )
   }) else {
      return;
   };

   // SAFETY: every address was validated by `locate::hover_bar`.
   let syms = unsafe {
      HoverSymbols {
         orig_more,
         make_button: std::mem::transmute::<usize, MakeButtonFn>(found.make_button),
         push_child: std::mem::transmute::<usize, PushChildFn>(found.push_child),
         orig_dispatch,
         downcast_msg: std::mem::transmute::<usize, DowncastMsgFn>(found.downcast_msg),
         outer_tag: found.outer_tag,
         click_tag: found.click_tag,
         bounds_click_tag: found.bounds_click_tag,
         msg_id_offset: found.msg_id_offset,
         click_action_offset: found.click_action_offset,
         bounds_action_offset: found.bounds_action_offset,
      }
   };
   let _ = SYMS.set(syms);
   log::info!(
      "desktop hover bar: hooked more @ {:#x}, dispatch @ {:#x} (outer {:#x}, click {:#x}, bounds \
       {:#x})",
      found.more_button,
      found.dispatch_msg,
      found.outer_tag,
      found.click_tag,
      found.bounds_click_tag,
   );
}

/// Registers a wasm plugin's hover-bar button.
pub fn wasm_added(action: &WasmAction) -> Result<(), UiRefusal> {
   if !ready() {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   let icon_name = match &action.row.icon {
      Some(IconSpec::Mana(name)) => Some(name.as_str()),
      Some(IconSpec::Svg(_) | IconSpec::Url(_)) | None => None,
   };
   let Some(icon) = context_menu::map_icon(icon_name) else {
      return Err(UiRefusal::NotFoundInThisBuild);
   };

   let mut buttons = BUTTONS.write().unwrap_or_else(PoisonError::into_inner);
   let used: u16 = buttons.iter().fold(0, |mask, b| mask | (1u16 << b.slot));
   let Some(slot) = (0..MAX_BUTTONS).find(|&s| used & (1u16 << s) == 0) else {
      return Err(UiRefusal::Failed);
   };
   let slot = u8::try_from(slot).map_err(|_| UiRefusal::Failed)?;
   buttons.push(HoverButton {
      id: action.id,
      slot,
      tag: TAG_BASE + slot,
      element_id: gpui::intern_str(&format!("sunbird-hover-{}", action.id)),
      label: SmolStr::from_str(&action.row.label),
      icon,
      priority: action.priority,
      conditional: action.conditional,
   });
   buttons.sort_by_key(|button| (button.priority, button.id));
   let len = buttons.len();
   drop(buttons);

   VIS_CACHE
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .clear();
   ACTIVE_COUNT.store(len, Ordering::Release);
   let _ = click_worker();
   if action.conditional {
      let _ = vis_worker();
   }
   crate::accessories::invalidate_discord_windows();
   Ok(())
}

/// Removes wasm hover-bar button `action_id`.
pub fn wasm_removed(action_id: u64) {
   let mut buttons = BUTTONS.write().unwrap_or_else(PoisonError::into_inner);
   let before = buttons.len();
   buttons.retain(|button| button.id != action_id);
   let len = buttons.len();
   drop(buttons);
   if len != before {
      VIS_CACHE
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .clear();
      ACTIVE_COUNT.store(len, Ordering::Release);
      crate::accessories::invalidate_discord_windows();
   }
}

/// Schedules background visibility checks when a message row renders so the
/// cache is warm before the user hovers it.
pub fn rendered(message_id: u64) {
   if message_id == 0 || !active() {
      return;
   }
   let needed = conditional_mask();
   if needed == 0 {
      return;
   }
   let already = VIS_CACHE
      .read()
      .ok()
      .and_then(|cache| cache.get(message_id).copied())
      .is_some_and(|(evaluated, _)| evaluated & needed == needed);
   if !already {
      let _ = vis_worker().send(message_id);
   }
}

fn conditional_mask() -> u16 {
   BUTTONS
      .read()
      .map_or(0, |buttons| {
         buttons
            .iter()
            .filter(|button| button.conditional)
            .fold(0u16, |mask, b| mask | (1u16 << b.slot))
      })
}

fn is_visible(button: &HoverButton, message_id: u64) -> bool {
   if !button.conditional || message_id == 0 {
      return true;
   }
   let bit = 1u16 << button.slot;
   if let Some((evaluated, visible)) = VIS_CACHE
      .read()
      .ok()
      .and_then(|cache| cache.get(message_id).copied())
      && evaluated & bit != 0
   {
      return visible & bit != 0;
   }
   let _ = vis_worker().send(message_id);
   true
}

fn vis_worker() -> &'static mpsc::Sender<u64> {
   VIS_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-hover-vis".to_owned())
         .spawn(move || {
            while let Ok(first) = rx.recv() {
               let buttons: Vec<(u64, u8)> = BUTTONS.read().map_or_else(
                  |_| Vec::new(),
                  |buttons| {
                     buttons
                        .iter()
                        .filter(|button| button.conditional)
                        .map(|button| (button.id, button.slot))
                        .collect()
                  },
               );
               if buttons.is_empty() {
                  continue;
               }
               let mut changed = false;
               for message_id in batch(first, &rx) {
                  let Some(json) = crate::rows::json(message_id) else {
                     continue;
                  };
                  let mut eval_mask = 0u16;
                  let mut vis_mask = 0u16;
                  for &(action_id, slot) in &buttons {
                     let bit = 1u16 << slot;
                     eval_mask |= bit;
                     if phoenix_runtime::wasm_action_visible(action_id, &json) {
                        vis_mask |= bit;
                     }
                  }
                  let updated = {
                     let mut cache = VIS_CACHE.write().unwrap_or_else(PoisonError::into_inner);
                     let prev = cache.get(message_id).copied().unwrap_or((0, 0));
                     let next = (prev.0 | eval_mask, (prev.1 & !eval_mask) | vis_mask);
                     if next == prev {
                        false
                     } else {
                        cache.insert(message_id, next);
                        true
                     }
                  };
                  if updated {
                     changed = true;
                  }
               }
               if changed {
                  crate::accessories::invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

fn click_worker() -> &'static mpsc::Sender<(u64, u64)> {
   CLICK_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<(u64, u64)>();
      let _ = std::thread::Builder::new()
         .name("sunbird-hover-act".to_owned())
         .spawn(move || {
            let mut last: Option<(u64, u64, Instant)> = None;
            while let Ok((action_id, message_id)) = rx.recv() {
               let now = Instant::now();
               if last.is_some_and(|(a, m, at)| {
                  a == action_id && m == message_id && now.duration_since(at) < CLICK_DEDUP
               }) {
                  continue;
               }
               last = Some((action_id, message_id, now));
               let json = context_menu::message_json(message_id, 0);
               phoenix_runtime::wasm_action_press(action_id, None, &json);
            }
         });
      tx
   })
}

/// Reads `message_id` from Discord's hover-bar context (`*(*ctx + 8)`).
///
/// # Safety
///
/// `ctx` is the live context pointer passed to `more_button_closure`.
const unsafe fn read_message_id(ctx: *const *const c_void) -> u64 {
   // SAFETY: caller guarantees `ctx` is live; each intermediate pointer is
   // checked for null before dereference.
   unsafe {
      let inner = ctx.read_unaligned();
      if inner.is_null() {
         return 0;
      }
      let id_ptr = inner
         .cast::<u8>()
         .add(8)
         .cast::<*const u64>()
         .read_unaligned();
      if id_ptr.is_null() {
         return 0;
      }
      id_ptr.read_unaligned()
   }
}

unsafe extern "C" fn more_button_detour(
   bar: *mut c_void,
   show_more: *const u8,
   ctx: *const *const c_void,
) -> *mut c_void {
   let Some(syms) = SYMS.get() else {
      return bar;
   };
   let mut bar = bar;
   // SAFETY: `show_more` is Discord's `&bool` for `when(show_more, ...)`.
   let show = !show_more.is_null() && unsafe { *show_more } == 1;
   if ACTIVE_COUNT.load(Ordering::Acquire) > 0 && show && !bar.is_null() && !ctx.is_null() {
      // SAFETY: `ctx` is Discord's live hover-bar context for this call.
      let message_id = unsafe { read_message_id(ctx) };
      let _ = panic::catch_unwind(AssertUnwindSafe(|| {
         let buttons = BUTTONS
            .read()
            .map_or_else(|_| Vec::new(), |guard| guard.clone());
         for button in &buttons {
            if !is_visible(button, message_id) {
               continue;
            }
            // SAFETY: `ctx`, `element_id`, `label` (inline SmolStr, no heap
            // drop), and `bar` match `make_button` and `push_child`'s decoded
            // x86-64 System V signatures.
            let elem = unsafe {
               (syms.make_button)(
                  ctx,
                  button.element_id.as_ptr(),
                  button.element_id.len(),
                  u32::from(button.icon),
                  &raw const button.label,
                  button.tag,
               )
            };
            if !elem.is_null() {
               // SAFETY: `elem` is a fresh button node returned by `make_button`.
               bar = unsafe { (syms.push_child)(bar, elem) };
            }
         }
      }));
   }
   // SAFETY: forwards to Discord's original `More` button closure.
   unsafe { (syms.orig_more)(bar, show_more, ctx) }
}

enum Intercept {
   Click(u8, u64),
   Drop,
   Pass,
}

unsafe extern "C" fn dispatch_msg_detour(
   handler: *const c_void,
   msg_arc: *const c_void,
   window: *mut c_void,
   app: *mut c_void,
) {
   let Some(syms) = SYMS.get() else {
      return;
   };
   if ACTIVE_COUNT.load(Ordering::Acquire) > 0 && !msg_arc.is_null() {
      // SAFETY: `msg_arc` is `&Arc<dyn Any>`, forwarded to Discord's own
      // `Arc::<dyn Any>::downcast_ref::<MessagesMsg>`.
      let msg = unsafe { (syms.downcast_msg)(msg_arc) };
      if !msg.is_null() {
         // SAFETY: `msg` is a live `&MessagesMsg`; tags and offsets were
         // decoded by `locate::hover_bar`.
         let intercepted = unsafe {
            let outer = msg.cast::<u64>().read_unaligned();
            let inner = msg.add(8).cast::<u64>().read_unaligned();
            if outer == syms.outer_tag && inner == syms.click_tag {
               let tag = msg.add(syms.click_action_offset).read();
               if tag >= TAG_BASE {
                  let mid = msg.add(syms.msg_id_offset).cast::<u64>().read_unaligned();
                  Intercept::Click(tag, mid)
               } else {
                  Intercept::Pass
               }
            } else if outer == syms.outer_tag && inner == syms.bounds_click_tag {
               // Anchor-bounds reporting fires every paint frame for hover
               // buttons; drop our custom tags silently without treating them
               // as clicks.
               let tag = msg.add(syms.bounds_action_offset).read();
               if tag >= TAG_BASE {
                  Intercept::Drop
               } else {
                  Intercept::Pass
               }
            } else {
               Intercept::Pass
            }
         };
         match intercepted {
            Intercept::Click(tag, message_id) => {
               let action_id = BUTTONS.read().ok().and_then(|buttons| {
                  buttons
                     .iter()
                     .find(|button| button.tag == tag)
                     .map(|button| button.id)
               });
               if let Some(action_id) = action_id {
                  let _ = click_worker().send((action_id, message_id));
               }
               return;
            },
            Intercept::Drop => return,
            Intercept::Pass => {},
         }
      }
   }
   // SAFETY: forwards all arguments verbatim to Discord's `MessagesMsg` dispatcher.
   unsafe { (syms.orig_dispatch)(handler, msg_arc, window, app) }
}
