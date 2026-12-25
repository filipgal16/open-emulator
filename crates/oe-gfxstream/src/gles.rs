//! Our place between the guest's programs and the library's OpenGL ES.
//!
//! In a save the library forgets a few things that programs rely on, and some of them it even crashes without. Every
//! channel takes its functions from a table of the library's when it opens. Before the first one does, we put ours in
//! the place of some: they pass on what they are told, and see to what would be forgotten.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::cpp::{code, is_named, is_table, peek};
use crate::saving::Stream;
use crate::{Error, arrays, fences, levels, notes, queries, samplers, textures};

/// The functions we need, each with its place in the library's table, what it takes, and the one of ours that takes
/// its place. Those of OpenGL ES also have the name that their code knows.
macro_rules! functions {
    (
        egl { $($egl_place:literal $egl:ident ($($egl_kind:ty),*) $(-> $egl_result:ty)? $(=> $egl_ours:path)?;)* }
        gles { $($place:literal $name:ident $text:literal ($($kind:ty),*) $(-> $result:ty)? $(=> $ours:path)?;)* }
    ) => {
        /// The library's own functions.
        pub struct Theirs {
            $(pub $egl: unsafe extern "C" fn($($egl_kind),*) $(-> $egl_result)?,)*
            $(pub $name: unsafe extern "C" fn($($kind),*) $(-> $result)?,)*
        }

        impl Theirs {
            unsafe fn read(egl: *const usize, gles: *const usize, module: usize) -> Result<Self, Error> {
                // SAFETY: the caller has the right tables, which are longer than any place here. A function that has
                // the right place or name has the signature that goes with it.
                unsafe {
                    Ok(Self {
                        $($egl: std::mem::transmute::<usize, unsafe extern "C" fn($($egl_kind),*) $(-> $egl_result)?>(egl.add($egl_place).read()),)*
                        $($name: {
                            let function = gles.add($place).read();
                            if !is_named(function, concat!("translator::gles2::", $text), module) {
                                return Err(Error::Unknown($text));
                            }
                            std::mem::transmute::<usize, unsafe extern "C" fn($($kind),*) $(-> $result)?>(function)
                        },)*
                    })
                }
            }

            unsafe fn replace(&self, egl: *mut usize, gles: *mut usize) {
                // SAFETY: the caller has the right tables. Each place is the one of the function that ours stands for.
                unsafe {
                    $($(egl.add($egl_place).write(address_like(&self.$egl, $egl_ours));)?)*
                    $($(gles.add($place).write(address_like(&self.$name, $ours));)?)*
                }
            }

            /// Those of OpenGL ES that ours stand for, each with ours.
            fn pairs(&self) -> Vec<[usize; 2]> {
                [$($(Some([address_like(&self.$name, self.$name), address_like(&self.$name, $ours)]),)?)*].into_iter().flatten().collect()
            }
        }
    };
}

/// How many functions the library's table for EGL has. Another version would have another number of them.
const EGL_FUNCTIONS: usize = 55;

functions! {
    egl {
        14 create_context (usize, usize, usize, *const i32) -> usize => notes::create;
        15 destroy_context (usize, usize) -> u32 => notes::destroy;
        16 make_current (usize, usize, usize, usize) -> u32 => notes::make_current;
        44 load_context (usize, *const i32, *mut Stream<'_>) -> usize => notes::load;
        47 save_context (usize, usize, *mut Stream<'_>) -> u32 => notes::save;
    }
    gles {
        0 activate "glActiveTexture" (u32);
        1 bind_buffer "glBindBuffer" (u32, u32);
        2 bind_texture "glBindTexture" (u32, u32) => textures::bind;
        20 delete_buffers "glDeleteBuffers" (i32, *const u32) => arrays::delete_buffers;
        21 delete_textures "glDeleteTextures" (i32, *const u32) => textures::delete;
        37 get_error "glGetError" () -> u32;
        39 get_integer "glGetIntegerv" (u32, *mut i32);
        45 ask_texture "glGetTexParameteriv" (u32, u32, *mut i32);
        49 is_buffer "glIsBuffer" (u32) -> u8;
        51 is_texture "glIsTexture" (u32) -> u8;
        56 store_with_samples "glRenderbufferStorageMultisample" (u32, i32, u32, i32, i32) => notes::store_with_samples;
        57 coverage "glSampleCoverage" (f32, u8) => notes::coverage;
        63 set_texture "glTexParameteri" (u32, u32, i32) => levels::set;
        65 upload "glTexSubImage2D" (u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
        121 blend_colour "glBlendColor" (f32, f32, f32, f32) => notes::blend_colour;
        127 attribute_1 "glVertexAttrib1f" (u32, f32) => notes::attribute_1;
        128 attribute_1_from "glVertexAttrib1fv" (u32, *const [f32; 1]) => notes::attribute_1_from;
        129 attribute_2 "glVertexAttrib2f" (u32, f32, f32) => notes::attribute_2;
        130 attribute_2_from "glVertexAttrib2fv" (u32, *const [f32; 2]) => notes::attribute_2_from;
        131 attribute_3 "glVertexAttrib3f" (u32, f32, f32, f32) => notes::attribute_3;
        132 attribute_3_from "glVertexAttrib3fv" (u32, *const [f32; 3]) => notes::attribute_3_from;
        133 attribute_4 "glVertexAttrib4f" (u32, f32, f32, f32, f32) => notes::attribute_4;
        134 attribute_4_from "glVertexAttrib4fv" (u32, *const [f32; 4]) => notes::attribute_4_from;
        135 set "glVertexAttribPointer" (u32, i32, u32, u8, i32, *const c_void) => arrays::set;
        184 bind_framebuffer "glBindFramebuffer" (u32, u32);
        186 attach_texture "glFramebufferTexture2D" (u32, u32, u32, u32, i32) => notes::attach_texture;
        189 delete_framebuffers "glDeleteFramebuffers" (i32, *const u32) => notes::delete_framebuffers;
        190 is_store "glIsRenderbuffer" (u32) -> u8;
        191 bind_store "glBindRenderbuffer" (u32, u32);
        192 delete_stores "glDeleteRenderbuffers" (i32, *const u32) => notes::delete_stores;
        194 store "glRenderbufferStorage" (u32, u32, i32, i32) => notes::store;
        196 attach_store "glFramebufferRenderbuffer" (u32, u32, u32, u32) => notes::attach_store;
        202 set_to "glVertexAttribPointerWithDataSize" (u32, i32, u32, u8, i32, *const c_void, i32) => arrays::set_to;
        // OpenGL ES 2 only has these as an extension. Those of 3 are the same.
        205 bind_array "glBindVertexArrayOES" (u32);
        206 delete_arrays "glDeleteVertexArraysOES" (i32, *const u32) => arrays::delete;
        207 generate_arrays "glGenVertexArraysOES" (i32, *mut u32) => arrays::generate;
        216 generate_arrays_3 "glGenVertexArraysOES" (i32, *mut u32) => arrays::generate;
        218 delete_arrays_3 "glDeleteVertexArraysOES" (i32, *const u32) => arrays::delete;
        223 bind_part "glBindBufferRange" (u32, u32, u32, isize, isize) => notes::bind_part;
        224 bind_whole_buffer "glBindBufferBase" (u32, u32, u32) => notes::bind_whole_buffer;
        253 whole_attribute "glVertexAttribI4i" (u32, i32, i32, i32, i32) => notes::whole_attribute;
        254 positive_attribute "glVertexAttribI4ui" (u32, u32, u32, u32, u32) => notes::positive_attribute;
        255 whole_attribute_from "glVertexAttribI4iv" (u32, *const [i32; 4]) => notes::whole_attribute_from;
        256 positive_attribute_from "glVertexAttribI4uiv" (u32, *const [u32; 4]) => notes::positive_attribute_from;
        257 set_whole "glVertexAttribIPointer" (u32, i32, u32, i32, *const c_void) => arrays::set_whole;
        260 set_pace "glVertexAttribDivisor" (u32, u32) => arrays::set_pace;
        264 set_fence "glFenceSync" (u32, u32) -> u64 => fences::set;
        265 wait "glClientWaitSync" (u64, u32, u64) -> u32 => fences::wait;
        266 wait_later "glWaitSync" (u64, u32, u64) => fences::wait_later;
        267 delete_fence "glDeleteSync" (u64) => fences::delete;
        268 is_fence "glIsSync" (u64) -> u8 => fences::is_fence;
        269 ask_fence "glGetSynciv" (u64, u32, i32, *mut i32, *mut i32) => fences::ask;
        275 attach_layer "glFramebufferTextureLayer" (u32, u32, u32, i32, i32) => notes::attach_layer;
        277 make_levels "glTexStorage2D" (u32, i32, u32, i32, i32) => levels::make;
        281 delete_feedbacks "glDeleteTransformFeedbacks" (i32, *const u32) => notes::delete_feedbacks;
        282 bind_feedback "glBindTransformFeedback" (u32, u32) => notes::bind_feedback;
        291 set_sampler_to "glSamplerParameterf" (u32, u32, f32);
        292 set_sampler "glSamplerParameteri" (u32, u32, i32);
        293 set_sampler_to_from "glSamplerParameterfv" (u32, u32, *const f32) => samplers::set_to_from;
        294 set_sampler_from "glSamplerParameteriv" (u32, u32, *const i32) => samplers::set_from;
        298 generate_queries "glGenQueries" (i32, *mut u32) => queries::generate;
        299 delete_queries "glDeleteQueries" (i32, *const u32) => queries::delete;
        300 begin_query "glBeginQuery" (u32, u32) => queries::begin;
        301 end_query "glEndQuery" (u32) => queries::end;
        302 ask_kind "glGetQueryiv" (u32, u32, *mut i32) => queries::ask_kind;
        303 ask_query "glGetQueryObjectuiv" (u32, u32, *mut u32) => queries::ask;
        304 is_query "glIsQuery" (u32) -> u8 => queries::is_query;
        313 make_layers "glTexStorage3D" (u32, i32, u32, i32, i32, i32) => levels::make_layers;
        314 upload_layers "glTexSubImage3D" (u32, i32, i32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
        318 set_whole_to "glVertexAttribIPointerWithDataSize" (u32, i32, u32, i32, *const c_void, i32) => arrays::set_whole_to;
        320 show_oes "glTexBufferOES" (u32, u32, u32) => textures::show_oes;
        321 show_part_oes "glTexBufferRangeOES" (u32, u32, u32, isize, isize) => textures::show_part_oes;
        322 show "glTexBufferEXT" (u32, u32, u32) => textures::show;
        323 show_part "glTexBufferRangeEXT" (u32, u32, u32, isize, isize) => textures::show_part;
        383 image "glBindImageTexture" (u32, u32, i32, u8, i32, u32, u32) => notes::image;
        386 bind_corners "glBindVertexBuffer" (u32, u32, isize, i32) => arrays::bind_corners;
        387 set_place "glVertexAttribBinding" (u32, u32) => arrays::set_place;
        388 set_layout "glVertexAttribFormat" (u32, i32, u32, u8, u32) => arrays::set_layout;
        389 set_whole_layout "glVertexAttribIFormat" (u32, i32, u32, u32) => arrays::set_whole_layout;
        393 make_with_samples "glTexStorage2DMultisample" (u32, i32, u32, i32, i32, u8) => textures::make_with_samples;
        394 sample_mask "glSampleMaski" (u32, u32) => notes::sample_mask;
        396 set_frame "glFramebufferParameteri" (u32, u32, i32) => notes::set_frame;
    }
}

/// The address of a function of ours, which takes exactly what the library's does.
fn address_like<F: Copy>(_theirs: &F, ours: F) -> usize {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: functions are all that this is used for, and it has the size of one.
    unsafe { std::mem::transmute_copy(&ours) }
}

static THEIRS: OnceLock<Theirs> = OnceLock::new();

/// The library's functions. Nobody gets to ours before these are known.
pub fn theirs() -> &'static Theirs {
    THEIRS.get().expect("the library's own functions are kept first")
}

/// Puts our functions into the library's tables.
///
/// # Safety
/// The tables are the library's, for EGL and for OpenGL ES 2 and 3. No channel is open. `module` is the library.
pub unsafe fn slip_in(egl: *mut usize, gles: *mut usize, module: usize) -> Result<(), Error> {
    // SAFETY: as the caller promises.
    unsafe {
        if !is_table(egl, EGL_FUNCTIONS, module) {
            return Err(Error::Unknown("table of EGL in the order we know"));
        }
        let theirs = Theirs::read(egl, gles, module)?;
        let theirs = THEIRS.get_or_init(|| theirs);
        theirs.replace(egl, gles);
        replace_in_copy(&theirs.pairs(), module)
    }
}

/// In truth the channels take their functions from a copy of the table, which the first thread that draws makes. The
/// library starts one of its own for that, so that later ones are ready sooner. It is at work right now, and may have
/// been faster than us with some functions, or with all.
///
/// # Safety
/// The first of each pair is a function of the library's, and the second takes the same. `module` is the library.
unsafe fn replace_in_copy(pairs: &[[usize; 2]], module: usize) -> Result<(), Error> {
    /// It takes a few milliseconds.
    const PATIENCE: Duration = Duration::from_secs(5);
    /// Where the library writes down the address of the copy, when that is whole.
    const PLACE: usize = 0x15401F8;
    /// How many words the copy has, and how many of them are functions, at the least.
    const LENGTH: usize = 553;
    const FUNCTIONS: usize = 400;
    // SAFETY: passed on to the caller.
    let code = unsafe { code(module) };
    let begun = Instant::now();
    while begun.elapsed() < PATIENCE {
        // Another version of the library may have anything there.
        let copy = peek(module + PLACE, 1).first().copied().unwrap_or(0);
        if copy == 0 {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let words = peek(copy, LENGTH);
        let is_function = |word: &&usize| code.contains(word) || pairs.iter().any(|[_, ours]| ours == *word);
        let has = |pair: &[usize; 2]| words.iter().any(|word| pair.contains(word));
        if words.iter().filter(is_function).count() < FUNCTIONS || !pairs.iter().all(has) {
            break;
        }
        for (i, word) in words.iter().enumerate() {
            if let Some([_, ours]) = pairs.iter().find(|[theirs, _]| theirs == word) {
                // SAFETY: this is where the word was read, in an object that the library never frees. Nobody else
                // writes to it.
                unsafe { (copy as *mut usize).add(i).write_volatile(*ours) };
            }
        }
        return Ok(());
    }
    Err(Error::Unknown("copy of the table of OpenGL ES"))
}
