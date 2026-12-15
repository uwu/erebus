//! Hooks into Metal's render command encoder.
//!
//! GPUI's Metal renderer copies every primitive of a frame into one big `MTLBuffer` up
//! front, then for each batch it encodes:
//!
//! ```objc
//! [encoder setRenderPipelineState:quads];                       // labelled "quads"
//! [encoder setVertexBuffer:instances offset:quads_offset atIndex:2];
//! [encoder drawPrimitives:... instanceCount:len baseInstance:start];
//! ```
//!
//! The GPU doesn't look at the buffer until the command buffer is committed, so the draw
//! call is our chance to theme the instances it's about to read, in place. Unlike the other
//! backends we don't have to guess what's in the buffer either: GPUI labels its pipelines, so
//! the pipeline tells us the primitive type and the draw call tells us exactly which bytes.
//!
//! `id<MTLRenderCommandEncoder>` is a protocol. The class behind it is private and differs
//! per GPU driver, so we find it by creating a throwaway encoder on the device and then
//! swizzle that class.

use std::{
    ffi::CStr,
    mem::transmute,
    ops::Range,
    ptr,
    sync::{Mutex, MutexGuard, PoisonError, RwLock},
};

use erebus_backend::PrimitiveKind;
use fxhash::FxHashMap;

use crate::objc::{
    Class, Id, Imp, MTL_PIXEL_FORMAT_BGRA8_UNORM, MTL_STORAGE_MODE_MANAGED,
    MTL_TEXTURE_USAGE_RENDER_TARGET, NSRange, Sel, autoreleasepool, class_getInstanceMethod,
    class_getName, class_getSuperclass, class_replaceMethod, method_getImplementation,
    method_getTypeEncoding, msg_send, objc_getClass, object_getClass, release, sel,
};

/// Metal has 31 vertex buffer slots
const MAX_VERTEX_BUFFERS: usize = 31;

/// draws larger than this are never primitive batches
const MAX_PRIMITIVE_DRAW_BYTES: usize = 64 << 20;

/// GPUI only ever makes a handful of pipelines. If we see more than this, they're being
/// created and destroyed, and our cache is full of dangling keys.
const MAX_CACHED_PIPELINES: usize = 256;

//
// MARK: Swizzling
//

type SetRenderPipelineState = unsafe extern "C" fn(Id, Sel, Id);
type SetVertexBuffer = unsafe extern "C" fn(Id, Sel, Id, usize, usize);
type SetVertexBufferOffset = unsafe extern "C" fn(Id, Sel, usize, usize);
type DrawInstanced = unsafe extern "C" fn(Id, Sel, usize, usize, usize, usize);
type DrawInstancedBase = unsafe extern "C" fn(Id, Sel, usize, usize, usize, usize, usize);
type EndEncoding = unsafe extern "C" fn(Id, Sel);

/// The real implementations of everything we replaced on one encoder class.
#[derive(Clone, Copy)]
struct Originals {
    set_render_pipeline_state: SetRenderPipelineState,
    set_vertex_buffer: SetVertexBuffer,
    end_encoding: EndEncoding,
    // not every class is guaranteed to have all of these, and GPUI only needs one of the draws
    set_vertex_buffer_offset: Option<SetVertexBufferOffset>,
    draw_instanced: Option<DrawInstanced>,
    draw_instanced_base: Option<DrawInstancedBase>,
}

/// keyed by class pointer
static ORIGINALS: RwLock<Option<FxHashMap<usize, Originals>>> = RwLock::new(None);

/// Finds the original methods for an encoder, which were recorded for its class or (if
/// something subclassed it at runtime) one of its superclasses.
unsafe fn originals_for(encoder: Id) -> Option<Originals> {
    let guard = ORIGINALS.read().unwrap_or_else(PoisonError::into_inner);
    let originals = guard.as_ref()?;

    let mut class = unsafe { object_getClass(encoder) };
    while !class.is_null() {
        if let Some(found) = originals.get(&(class as usize)) {
            return Some(*found);
        }
        class = unsafe { class_getSuperclass(class) };
    }

    None
}

/// runs after a `MTLDevice` is handed to the app.
///
/// We find the class of the device's render command encoders and replace the methods we
/// care about on it.
///
/// # Safety
///
/// `device` must be nil or a valid `id<MTLDevice>`.
pub unsafe fn device_create(device: Id) {
    if device.is_null() {
        return;
    }

    // compile themes for the first time
    #[cfg(not(test))]
    erebus_backend::themes::start("metal");

    let Some(class) = (unsafe { encoder_class(device) }) else {
        log::error!("couldn't create a render command encoder to hook");
        return;
    };

    unsafe { hook_encoder_class(class) };
}

/// Builds a render pass that draws to a tiny offscreen texture. Returns the texture
/// (retained) and the pass descriptor (autoreleased).
unsafe fn offscreen_pass(device: Id) -> Option<(Id, Id)> {
    unsafe {
        let descriptor = msg_send!(
            Id,
            objc_getClass(c"MTLTextureDescriptor".as_ptr()),
            sel(c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:"),
            MTL_PIXEL_FORMAT_BGRA8_UNORM => usize,
            4 => usize,
            4 => usize,
            false => bool,
        );
        if descriptor.is_null() {
            return None;
        }
        msg_send!((), descriptor, sel(c"setUsage:"), MTL_TEXTURE_USAGE_RENDER_TARGET => usize);

        let texture = msg_send!(Id, device, sel(c"newTextureWithDescriptor:"), descriptor => Id);
        if texture.is_null() {
            return None;
        }

        let pass = msg_send!(
            Id,
            objc_getClass(c"MTLRenderPassDescriptor".as_ptr()),
            sel(c"renderPassDescriptor"),
        );
        let attachments = msg_send!(Id, pass, sel(c"colorAttachments"));
        let attachment = msg_send!(Id, attachments, sel(c"objectAtIndexedSubscript:"), 0 => usize);
        if attachment.is_null() {
            release(texture);
            return None;
        }
        msg_send!((), attachment, sel(c"setTexture:"), texture => Id);

        Some((texture, pass))
    }
}

/// Creates a render command encoder on `device`, just to see what class it is.
unsafe fn encoder_class(device: Id) -> Option<Class> {
    unsafe {
        autoreleasepool(|| {
            let (texture, pass) = offscreen_pass(device)?;
            let queue = msg_send!(Id, device, sel(c"newCommandQueue"));

            let mut class = None;
            if !queue.is_null() {
                // never committed, so none of this reaches the GPU
                let command_buffer = msg_send!(Id, queue, sel(c"commandBuffer"));
                let encoder = if command_buffer.is_null() {
                    ptr::null_mut()
                } else {
                    msg_send!(
                        Id,
                        command_buffer,
                        sel(c"renderCommandEncoderWithDescriptor:"),
                        pass => Id,
                    )
                };

                if !encoder.is_null() {
                    class = Some(object_getClass(encoder));
                    msg_send!((), encoder, sel(c"endEncoding"));
                }
            }

            release(queue);
            release(texture);
            class
        })
    }
}

/// The implementation `class` currently responds to `name` with, inherited or not.
unsafe fn implementation(class: Class, name: &CStr) -> Option<Imp> {
    unsafe {
        let method = class_getInstanceMethod(class, sel(name));
        if method.is_null() {
            return None;
        }
        method_getImplementation(method)
    }
}

/// Makes `class` respond to `name` with `imp`.
///
/// `class_replaceMethod` only touches `class` itself: if the method was inherited then this
/// adds an override rather than changing the superclass for everyone else.
unsafe fn replace(class: Class, name: &CStr, imp: *const ()) {
    unsafe {
        let method = class_getInstanceMethod(class, sel(name));
        if method.is_null() {
            return;
        }
        class_replaceMethod(
            class,
            sel(name),
            transmute::<*const (), Imp>(imp),
            method_getTypeEncoding(method),
        );
    }
}

const SET_RENDER_PIPELINE_STATE: &CStr = c"setRenderPipelineState:";
const SET_VERTEX_BUFFER: &CStr = c"setVertexBuffer:offset:atIndex:";
const SET_VERTEX_BUFFER_OFFSET: &CStr = c"setVertexBufferOffset:atIndex:";
const DRAW_INSTANCED: &CStr = c"drawPrimitives:vertexStart:vertexCount:instanceCount:";
const DRAW_INSTANCED_BASE: &CStr =
    c"drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:";
const END_ENCODING: &CStr = c"endEncoding";

unsafe fn hook_encoder_class(class: Class) {
    let mut guard = ORIGINALS.write().unwrap_or_else(PoisonError::into_inner);
    let hooked = guard.get_or_insert_with(FxHashMap::default);

    // Already hooked, either directly or through a superclass. The second case matters: our
    // hooks find their originals by walking up from the object's class, so hooking below an
    // already hooked class would have the subclass's "original" (the superclass's hook) find
    // the subclass's entry again and recurse forever.
    let mut ancestor = class;
    while !ancestor.is_null() {
        if hooked.contains_key(&(ancestor as usize)) {
            return;
        }
        ancestor = unsafe { class_getSuperclass(ancestor) };
    }

    let name = unsafe { CStr::from_ptr(class_getName(class)) }.to_string_lossy();

    let originals = unsafe {
        let (Some(set_render_pipeline_state), Some(set_vertex_buffer), Some(end_encoding)) = (
            implementation(class, SET_RENDER_PIPELINE_STATE),
            implementation(class, SET_VERTEX_BUFFER),
            implementation(class, END_ENCODING),
        ) else {
            log::error!("{name} is missing methods we need to hook");
            return;
        };

        Originals {
            set_render_pipeline_state: transmute::<Imp, SetRenderPipelineState>(
                set_render_pipeline_state,
            ),
            set_vertex_buffer: transmute::<Imp, SetVertexBuffer>(set_vertex_buffer),
            end_encoding: transmute::<Imp, EndEncoding>(end_encoding),
            set_vertex_buffer_offset: implementation(class, SET_VERTEX_BUFFER_OFFSET)
                .map(|imp| transmute::<Imp, SetVertexBufferOffset>(imp)),
            draw_instanced: implementation(class, DRAW_INSTANCED)
                .map(|imp| transmute::<Imp, DrawInstanced>(imp)),
            draw_instanced_base: implementation(class, DRAW_INSTANCED_BASE)
                .map(|imp| transmute::<Imp, DrawInstancedBase>(imp)),
        }
    };

    // record the originals before swapping anything in, since another thread could call a
    // hook the instant it's installed (it'll wait on the lock we're holding)
    hooked.insert(class as usize, originals);

    unsafe {
        replace(
            class,
            SET_RENDER_PIPELINE_STATE,
            setRenderPipelineState as *const (),
        );
        replace(class, SET_VERTEX_BUFFER, setVertexBuffer as *const ());
        replace(
            class,
            SET_VERTEX_BUFFER_OFFSET,
            setVertexBufferOffset as *const (),
        );
        replace(class, DRAW_INSTANCED, drawPrimitives as *const ());
        replace(
            class,
            DRAW_INSTANCED_BASE,
            drawPrimitivesBaseInstance as *const (),
        );
        replace(class, END_ENCODING, endEncoding as *const ());
    }

    log::info!("hooked render command encoder class {name}");
}

//
// MARK: Encoder tracking
//

#[derive(Clone, Copy, Default)]
struct Slot {
    /// `id<MTLBuffer>`, or 0 if nothing is bound
    buffer: usize,
    offset: usize,
}

/// What's been bound to a render command encoder so far.
#[derive(Default)]
struct Encoder {
    /// the primitive that the current pipeline draws, if it's one of GPUI's
    pipeline: Option<PrimitiveKind>,

    /// the vertex buffers bound right now
    slots: [Slot; MAX_VERTEX_BUFFERS],

    /// Byte ranges of buffers that we've already themed through this encoder, as
    /// `(buffer, range)`. Kept disjoint.
    ///
    /// GPUI draws some instances more than once (`opaque_quads` draws the whole quad array,
    /// then `quads` draws it again batch by batch) and a theme should only see them once.
    themed: Vec<(usize, Range<usize>)>,
}

impl Encoder {
    /// The parts of `range` in `buffer` that haven't been themed yet.
    fn unthemed(&self, buffer: usize, range: Range<usize>) -> Vec<Range<usize>> {
        let mut pieces = vec![range];

        for (_, done) in self.themed.iter().filter(|(themed, _)| *themed == buffer) {
            pieces = pieces
                .into_iter()
                .flat_map(|piece| {
                    [
                        piece.start..piece.end.min(done.start),
                        piece.start.max(done.end)..piece.end,
                    ]
                })
                .filter(|piece| piece.start < piece.end)
                .collect();
        }

        pieces
    }

    fn mark_themed(&mut self, buffer: usize, mut range: Range<usize>) {
        // absorb anything this overlaps or touches so the list stays short
        self.themed.retain(|(themed, done)| {
            let joins = *themed == buffer && done.start <= range.end && range.start <= done.end;
            if joins {
                range = range.start.min(done.start)..range.end.max(done.end);
            }
            !joins
        });

        self.themed.push((buffer, range));
    }
}

#[derive(Default)]
struct Tracked {
    /// keyed by encoder pointer. Entries are removed by `endEncoding`, which Metal requires
    /// before an encoder is released.
    encoders: FxHashMap<usize, Encoder>,

    /// what each `MTLRenderPipelineState` we've seen draws, keyed by pointer
    pipelines: FxHashMap<usize, Option<PrimitiveKind>>,

    /// Instances get copied here to be themed, rather than themed in the buffer itself.
    ///
    /// GPUI allocates its instance buffers write-combined, which makes reading them back
    /// slow, and themes need to read. This way the mapping is read once.
    scratch: Vec<u64>,
}

static TRACKED: Mutex<Option<Tracked>> = Mutex::new(None);

fn tracked() -> MutexGuard<'static, Option<Tracked>> {
    TRACKED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Works out which primitive a pipeline draws from the label GPUI gave it.
///
/// see `MetalRenderer::new` in GPUI for the list of these.
unsafe fn pipeline_kind(pipeline: Id) -> Option<PrimitiveKind> {
    unsafe {
        autoreleasepool(|| {
            let label = msg_send!(Id, pipeline, sel(c"label"));
            if label.is_null() {
                return None;
            }

            let label = msg_send!(*const std::ffi::c_char, label, sel(c"UTF8String"));
            if label.is_null() {
                return None;
            }

            match CStr::from_ptr(label).to_bytes() {
                b"quads" | b"opaque_quads" => Some(PrimitiveKind::Quad),
                b"shadows" => Some(PrimitiveKind::Shadow),
                b"underlines" => Some(PrimitiveKind::Underline),
                b"monochrome_sprites" => Some(PrimitiveKind::MonochromeSprite),
                b"subpixel_sprites" => Some(PrimitiveKind::SubpixelSprite),
                b"polychrome_sprites" => Some(PrimitiveKind::PolychromeSprite),
                // paths, surfaces, or not GPUI at all
                _ => None,
            }
        })
    }
}

/// runs instead of `-[MTLRenderCommandEncoder setRenderPipelineState:]`
#[allow(non_snake_case)]
unsafe extern "C" fn setRenderPipelineState(this: Id, cmd: Sel, pipeline: Id) {
    let Some(original) = (unsafe { originals_for(this) }) else {
        return; // unreachable: we only hook classes we recorded
    };

    {
        let mut guard = tracked();
        let state = guard.get_or_insert_with(Tracked::default);

        let kind = match state.pipelines.get(&(pipeline as usize)) {
            Some(kind) => *kind,
            None => {
                let kind = if pipeline.is_null() {
                    None
                } else {
                    unsafe { pipeline_kind(pipeline) }
                };

                if state.pipelines.len() >= MAX_CACHED_PIPELINES {
                    state.pipelines.clear();
                }
                state.pipelines.insert(pipeline as usize, kind);
                kind
            }
        };

        state.encoders.entry(this as usize).or_default().pipeline = kind;
    }

    unsafe { (original.set_render_pipeline_state)(this, cmd, pipeline) }
}

/// runs instead of `-[MTLRenderCommandEncoder setVertexBuffer:offset:atIndex:]`
#[allow(non_snake_case)]
unsafe extern "C" fn setVertexBuffer(this: Id, cmd: Sel, buffer: Id, offset: usize, index: usize) {
    let Some(original) = (unsafe { originals_for(this) }) else {
        return;
    };

    if index < MAX_VERTEX_BUFFERS {
        let mut guard = tracked();
        let state = guard.get_or_insert_with(Tracked::default);

        state.encoders.entry(this as usize).or_default().slots[index] = Slot {
            buffer: buffer as usize,
            offset,
        };
    }

    unsafe { (original.set_vertex_buffer)(this, cmd, buffer, offset, index) }
}

/// runs instead of `-[MTLRenderCommandEncoder setVertexBufferOffset:atIndex:]`
#[allow(non_snake_case)]
unsafe extern "C" fn setVertexBufferOffset(this: Id, cmd: Sel, offset: usize, index: usize) {
    let Some(original) = (unsafe { originals_for(this) }) else {
        return;
    };

    if index < MAX_VERTEX_BUFFERS {
        let mut guard = tracked();
        let state = guard.get_or_insert_with(Tracked::default);

        state.encoders.entry(this as usize).or_default().slots[index].offset = offset;
    }

    if let Some(set_vertex_buffer_offset) = original.set_vertex_buffer_offset {
        unsafe { set_vertex_buffer_offset(this, cmd, offset, index) }
    }
}

/// runs instead of `-[MTLRenderCommandEncoder endEncoding]`
#[allow(non_snake_case)]
unsafe extern "C" fn endEncoding(this: Id, cmd: Sel) {
    let Some(original) = (unsafe { originals_for(this) }) else {
        return;
    };

    if let Some(state) = tracked().as_mut() {
        state.encoders.remove(&(this as usize));
    }

    unsafe { (original.end_encoding)(this, cmd) }
}

//
// MARK: Theming
//
// Okay this is the fun part. By the time a draw is encoded, GPUI has already written the
// instances it refers to and the GPU hasn't read them yet.
//

/// runs instead of
/// `-[MTLRenderCommandEncoder drawPrimitives:vertexStart:vertexCount:instanceCount:]`,
/// which is what older versions of GPUI draw with
#[allow(non_snake_case)]
unsafe extern "C" fn drawPrimitives(
    this: Id,
    cmd: Sel,
    primitive_type: usize,
    vertex_start: usize,
    vertex_count: usize,
    instance_count: usize,
) {
    let Some(original) = (unsafe { originals_for(this) }) else {
        return;
    };

    unsafe { theme_draw(this, instance_count, 0) };

    if let Some(draw_instanced) = original.draw_instanced {
        unsafe {
            draw_instanced(
                this,
                cmd,
                primitive_type,
                vertex_start,
                vertex_count,
                instance_count,
            )
        }
    }
}

/// runs instead of
/// `-[MTLRenderCommandEncoder drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:]`
#[allow(non_snake_case)]
unsafe extern "C" fn drawPrimitivesBaseInstance(
    this: Id,
    cmd: Sel,
    primitive_type: usize,
    vertex_start: usize,
    vertex_count: usize,
    instance_count: usize,
    base_instance: usize,
) {
    let Some(original) = (unsafe { originals_for(this) }) else {
        return;
    };

    unsafe { theme_draw(this, instance_count, base_instance) };

    if let Some(draw_instanced_base) = original.draw_instanced_base {
        unsafe {
            draw_instanced_base(
                this,
                cmd,
                primitive_type,
                vertex_start,
                vertex_count,
                instance_count,
                base_instance,
            )
        }
    }
}

/// Themes the instances that a draw on `encoder` is about to use.
unsafe fn theme_draw(encoder: Id, instance_count: usize, base_instance: usize) {
    let mut guard = tracked();
    let Some(Tracked {
        encoders, scratch, ..
    }) = guard.as_mut()
    else {
        return;
    };
    let Some(state) = encoders.get_mut(&(encoder as usize)) else {
        return;
    };

    // most draws in most apps end here
    let Some(kind) = state.pipeline else {
        return;
    };
    if instance_count == 0 || !themes_loaded() {
        return;
    }

    // instance `n` of the draw is read from `offset + (base_instance + n) * size`
    let size = kind.size();
    let (Some(skipped), Some(len)) = (
        base_instance.checked_mul(size),
        instance_count.checked_mul(size),
    ) else {
        return;
    };
    if len > MAX_PRIMITIVE_DRAW_BYTES {
        return;
    }

    // GPUI binds its instances at index 2 (index 1 in older versions), but there's no need to
    // rely on that when anything that isn't an array of `kind` gets rejected anyway
    for slot in state.slots {
        if slot.buffer == 0 {
            continue;
        }
        let buffer = slot.buffer as Id;

        let Some(start) = slot.offset.checked_add(skipped) else {
            continue;
        };
        let Some(end) = start.checked_add(len) else {
            continue;
        };

        // the draw must be within the buffer, and the buffer must be visible to the CPU
        // (`contents` is NULL for private buffers)
        let (buffer_len, contents) = unsafe {
            (
                msg_send!(usize, buffer, sel(c"length")),
                msg_send!(*mut u8, buffer, sel(c"contents")),
            )
        };
        if end > buffer_len || contents.is_null() {
            continue;
        }

        let mut found = false;

        for piece in state.unthemed(slot.buffer, start..end) {
            // what's left has to still be whole instances
            if (piece.start - start) % size != 0 || piece.len() % size != 0 {
                continue;
            }

            scratch.clear();
            scratch.resize(piece.len().div_ceil(8), 0);

            // SAFETY: scratch holds at least `piece.len()` bytes, and any alignment that a
            // primitive needs is satisfied by u64's.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(scratch.as_mut_ptr().cast::<u8>(), piece.len())
            };
            unsafe {
                ptr::copy_nonoverlapping(contents.add(piece.start), bytes.as_mut_ptr(), bytes.len())
            };

            // the pipeline says these are `kind`. make sure of it before letting a theme
            // scribble on someone's vertex data
            if !kind.matches(bytes) {
                continue;
            }
            found = true;

            if apply_themes(kind, bytes) {
                unsafe {
                    ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        contents.add(piece.start),
                        bytes.len(),
                    );

                    // make any changes we made visible to the GPU. only managed buffers (i.e.
                    // Intel macs) keep a separate copy there that needs to be told.
                    if msg_send!(usize, buffer, sel(c"storageMode")) == MTL_STORAGE_MODE_MANAGED {
                        msg_send!(
                            (),
                            buffer,
                            sel(c"didModifyRange:"),
                            NSRange { location: piece.start, length: piece.len() } => NSRange,
                        );
                    }
                }
            }

            state.mark_themed(slot.buffer, piece);
        }

        if found {
            break;
        }
    }
}

#[cfg(not(test))]
fn themes_loaded() -> bool {
    !erebus_backend::themes::active_themes().is_empty()
}

/// Runs every active theme over `bytes`, which is an array of `kind`. Returns whether any of
/// them changed it.
#[cfg(not(test))]
fn apply_themes(kind: PrimitiveKind, bytes: &mut [u8]) -> bool {
    let mut changed = false;
    for theme in erebus_backend::themes::active_themes().iter_mut() {
        erebus_backend::preserve_renderer_metadata(bytes, kind, |bytes| {
            changed |= theme.apply(kind, bytes) == Some(true);
        });
    }
    changed
}

#[cfg(test)]
use tests::{apply_themes, themes_loaded};

#[cfg(test)]
mod tests {
    //! Drives the hooks with a real device, the same way GPUI's renderer would.

    use std::ffi::c_char;

    use erebus_theme::primitives::{Hsla, Quad};

    use super::*;
    use crate::objc::MTLCreateSystemDefaultDevice;

    /// `(kind, number of primitives)` of every array that reached the "theme"
    static APPLIED: Mutex<Vec<(PrimitiveKind, usize)>> = Mutex::new(Vec::new());

    pub fn themes_loaded() -> bool {
        true
    }

    /// stands in for a theme: bumps `order` of every quad by 100
    pub fn apply_themes(kind: PrimitiveKind, bytes: &mut [u8]) -> bool {
        APPLIED
            .lock()
            .unwrap()
            .push((kind, bytes.len() / kind.size()));

        if kind == PrimitiveKind::Quad {
            let (_, quads, _) = unsafe { bytes.align_to_mut::<Quad>() };
            for quad in quads {
                quad.order += 100;
            }
        }
        true
    }

    unsafe fn nsstring(text: &CStr) -> Id {
        unsafe {
            msg_send!(
                Id,
                objc_getClass(c"NSString".as_ptr()),
                sel(c"stringWithUTF8String:"),
                text.as_ptr() => *const c_char,
            )
        }
    }

    const SHADERS: &CStr = c"
        #include <metal_stdlib>
        using namespace metal;
        struct Out { float4 position [[position]]; };
        vertex Out v(uint id [[vertex_id]]) { return Out { float4(0.0, 0.0, 0.0, 1.0) }; }
        fragment float4 f() { return float4(1.0); }
    ";

    unsafe fn pipeline(device: Id, label: &CStr) -> Id {
        unsafe {
            let library = msg_send!(
                Id,
                device,
                sel(c"newLibraryWithSource:options:error:"),
                nsstring(SHADERS) => Id,
                ptr::null_mut() => Id,
                ptr::null_mut() => *mut Id,
            );
            assert!(!library.is_null(), "shaders failed to compile");

            let function =
                |name| msg_send!(Id, library, sel(c"newFunctionWithName:"), nsstring(name) => Id);

            let descriptor = msg_send!(
                Id,
                msg_send!(
                    Id,
                    objc_getClass(c"MTLRenderPipelineDescriptor".as_ptr()),
                    sel(c"alloc")
                ),
                sel(c"init"),
            );
            msg_send!((), descriptor, sel(c"setLabel:"), nsstring(label) => Id);
            msg_send!((), descriptor, sel(c"setVertexFunction:"), function(c"v") => Id);
            msg_send!((), descriptor, sel(c"setFragmentFunction:"), function(c"f") => Id);

            let attachments = msg_send!(Id, descriptor, sel(c"colorAttachments"));
            let attachment =
                msg_send!(Id, attachments, sel(c"objectAtIndexedSubscript:"), 0 => usize);
            msg_send!(
                (),
                attachment,
                sel(c"setPixelFormat:"),
                MTL_PIXEL_FORMAT_BGRA8_UNORM => usize,
            );

            let pipeline = msg_send!(
                Id,
                device,
                sel(c"newRenderPipelineStateWithDescriptor:error:"),
                descriptor => Id,
                ptr::null_mut() => *mut Id,
            );
            assert!(!pipeline.is_null(), "failed to create pipeline {label:?}");
            pipeline
        }
    }

    #[test]
    fn themes_instances_once_per_frame() {
        unsafe {
            let device = MTLCreateSystemDefaultDevice();
            if device.is_null() {
                eprintln!("no Metal device, skipping");
                return;
            }

            device_create(device);
            device_create(device); // hooking twice must be harmless

            autoreleasepool(|| {
                let quads_pipeline = pipeline(device, c"quads");
                let opaque_pipeline = pipeline(device, c"opaque_quads");
                let other_pipeline = pipeline(device, c"something_else");

                // like GPUI's instance buffer: quads somewhere in the middle of it
                const OFFSET: usize = 256;
                let quads: [Quad; 3] = std::array::from_fn(|index| Quad {
                    order: index as u32,
                    border_color: Hsla::WHITE,
                    ..Quad::default()
                });

                let buffer = msg_send!(
                    Id,
                    device,
                    sel(c"newBufferWithLength:options:"),
                    4096 => usize,
                    0 => usize,
                );
                let contents = msg_send!(*mut u8, buffer, sel(c"contents"));
                ptr::write_bytes(contents, 0xAA, 4096);
                let uploaded = contents.add(OFFSET).cast::<Quad>();
                ptr::copy_nonoverlapping(quads.as_ptr(), uploaded, quads.len());

                let (texture, pass) = offscreen_pass(device).unwrap();
                let queue = msg_send!(Id, device, sel(c"newCommandQueue"));
                let command_buffer = msg_send!(Id, queue, sel(c"commandBuffer"));
                let encoder = msg_send!(
                    Id,
                    command_buffer,
                    sel(c"renderCommandEncoderWithDescriptor:"),
                    pass => Id,
                );

                let imp = method_getImplementation(class_getInstanceMethod(
                    object_getClass(encoder),
                    sel(END_ENCODING),
                ));
                assert_eq!(
                    imp.map(|imp| imp as usize),
                    Some(endEncoding as *const () as usize),
                    "encoder class wasn't hooked"
                );

                let bind = |pipeline: Id| {
                    msg_send!((), encoder, sel(SET_RENDER_PIPELINE_STATE), pipeline => Id);
                    msg_send!(
                        (),
                        encoder,
                        sel(SET_VERTEX_BUFFER),
                        buffer => Id,
                        OFFSET => usize,
                        2 => usize,
                    );
                };
                let draw = |instances: usize, base: usize| {
                    msg_send!(
                        (),
                        encoder,
                        sel(DRAW_INSTANCED_BASE),
                        4 => usize, // MTLPrimitiveTypeTriangleStrip
                        0 => usize,
                        4 => usize,
                        instances => usize,
                        base => usize,
                    );
                };

                // a pipeline that isn't GPUI's is left alone, whatever is bound
                bind(other_pipeline);
                draw(3, 0);
                assert!(APPLIED.lock().unwrap().is_empty());

                // the opaque pass draws quads 0 and 1...
                bind(opaque_pipeline);
                draw(2, 0);
                // ...then the batches draw all of them again. only quad 2 is new
                bind(quads_pipeline);
                draw(1, 0);
                draw(2, 1);

                // out of bounds draws are ignored rather than read
                draw(1000, 0);

                msg_send!((), encoder, sel(END_ENCODING));
                assert!(tracked().as_ref().unwrap().encoders.is_empty());

                msg_send!((), command_buffer, sel(c"commit"));
                msg_send!((), command_buffer, sel(c"waitUntilCompleted"));

                assert_eq!(
                    *APPLIED.lock().unwrap(),
                    [(PrimitiveKind::Quad, 2), (PrimitiveKind::Quad, 1)]
                );

                // every quad was themed exactly once, and nothing around them was touched
                let themed = std::slice::from_raw_parts(uploaded, quads.len());
                assert_eq!(
                    themed.iter().map(|quad| quad.order).collect::<Vec<_>>(),
                    [100, 101, 102]
                );
                assert_eq!(themed[1].border_color, Hsla::WHITE);
                assert_eq!(*contents.add(OFFSET - 1), 0xAA);
                assert_eq!(*contents.add(OFFSET + size_of_val(&quads)), 0xAA);

                for object in [
                    queue,
                    texture,
                    buffer,
                    quads_pipeline,
                    opaque_pipeline,
                    other_pipeline,
                ] {
                    release(object);
                }
            });

            release(device);
        }
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn themed_ranges() {
        let mut encoder = Encoder::default();
        assert_eq!(encoder.unthemed(1, 0..10), [0..10]);

        encoder.mark_themed(1, 3..5);
        assert_eq!(encoder.unthemed(1, 0..10), [0..3, 5..10]);
        assert_eq!(encoder.unthemed(1, 3..5), []);
        assert_eq!(encoder.unthemed(2, 0..10), [0..10]); // different buffer

        // touching ranges merge
        encoder.mark_themed(1, 5..8);
        encoder.mark_themed(1, 0..3);
        assert_eq!(encoder.themed, [(1, 0..8)]);
        assert_eq!(encoder.unthemed(1, 6..12), [8..12]);
    }
}
