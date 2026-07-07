//! MLT tractor — multi-track timeline with transitions.

use crate::{MltError, MltPtr};
use super::profile::Profile;
use super::playlist::Playlist;
use super::transition::Transition;

pub struct Tractor {
    pub(crate) inner: MltPtr<ffi::mlt_tractor_s>,
}

impl Tractor {
    pub fn new(_profile: &Profile) -> Result<Self, MltError> {
        #[cfg(feature = "system-mlt")]
        {
            let ptr = unsafe { ffi::mlt_tractor_new() };
            if ptr.is_null() {
                return Err(MltError::Generic("tractor creation failed"));
            }
            // Set the MLT profile on the tractor
            unsafe {
                let key = std::ffi::CStr::from_bytes_with_nul(b"mlt_profile\0").unwrap();
                ffi::mlt_properties_set_data(
                    ffi::mlt_tractor_properties(ptr),
                    key.as_ptr(),
                    _profile.as_ptr() as *mut _,
                    0, None, None,
                );
            }
            Ok(Self { inner: MltPtr { ptr } })
        }
        #[cfg(not(feature = "system-mlt"))]
        {
            let _ = _profile;
            Err(MltError::NotInitialized)
        }
    }

    /// Connect a playlist (track) to this tractor at the given index.
    pub fn connect(&self, playlist: &Playlist, track_index: i32) {
        #[cfg(feature = "system-mlt")]
        unsafe {
            ffi::mlt_tractor_connect(self.inner.ptr, playlist.as_service_ptr());
            // Set the track index explicitly
            ffi::mlt_tractor_set_track(self.inner.ptr, playlist.as_producer_ptr(), track_index);
        }
        #[cfg(not(feature = "system-mlt"))]
        let _ = (playlist, track_index);
    }

    /// Plant a transition between two tracks.
    pub fn plant_transition(&self, transition: &Transition, a_track: i32, b_track: i32) {
        #[cfg(feature = "system-mlt")]
        unsafe {
            let field = ffi::mlt_tractor_field(self.inner.ptr);
            ffi::mlt_field_plant_transition(field, transition.as_ptr(), a_track, b_track);
        }
        #[cfg(not(feature = "system-mlt"))]
        let _ = (transition, a_track, b_track);
    }

    pub fn track_count(&self) -> i32 {
        #[cfg(feature = "system-mlt")]
        unsafe {
            let key = std::ffi::CStr::from_bytes_with_nul(b"tractor.count\0").unwrap();
            ffi::mlt_properties_get_int(ffi::mlt_tractor_properties(self.inner.ptr), key.as_ptr())
        }
        #[cfg(not(feature = "system-mlt"))]
        0
    }

    /// Pull a single frame from this tractor at the given position.
    /// Renders all tracks with transitions and returns the composited frame.
    pub fn get_frame(&self, position: i64) -> Option<super::frame::Frame> {
        #[cfg(feature = "system-mlt")]
        {
            // Set the position property on the tractor
            let key = std::ffi::CStr::from_bytes_with_nul(b"position\0").unwrap();
            unsafe {
                let props = ffi::mlt_tractor_properties(self.inner.ptr);
                ffi::mlt_properties_set_int(props, key.as_ptr(), position as i32);
            }

            let mut frame_ptr: *mut super::producer::ffi::mlt_frame_s = std::ptr::null_mut();
            let ret = unsafe {
                ffi::mlt_service_get_frame(
                    self.inner.ptr as *mut ffi::mlt_service_s,
                    &mut frame_ptr as *mut *mut super::producer::ffi::mlt_frame_s,
                    0,
                )
            };
            if ret != 0 || frame_ptr.is_null() {
                return None;
            }
            Some(super::frame::Frame {
                inner: MltPtr { ptr: frame_ptr },
            })
        }
        #[cfg(not(feature = "system-mlt"))]
        {
            let _ = position;
            None
        }
    }

    pub fn as_service_ptr(&self) -> *mut ffi::mlt_service_s {
        #[cfg(feature = "system-mlt")]
        { self.inner.ptr as *mut ffi::mlt_service_s }
        #[cfg(not(feature = "system-mlt"))]
        std::ptr::null_mut()
    }
}

impl Drop for Tractor {
    fn drop(&mut self) {
        #[cfg(feature = "system-mlt")]
        unsafe { ffi::mlt_tractor_close(self.inner.ptr); }
    }
}

unsafe impl Send for Tractor {}
unsafe impl Sync for Tractor {}

#[cfg(not(feature = "system-mlt"))]
mod ffi {
    #[allow(non_camel_case_types)]
    pub struct mlt_tractor_s { _private: [u8; 0] }
    #[allow(non_camel_case_types)]
    pub struct mlt_service_s { _private: [u8; 0] }
    #[allow(non_camel_case_types)]
    pub struct mlt_frame_s { _private: [u8; 0] }
}

#[cfg(feature = "system-mlt")]
mod ffi {
    pub use mlt_sys::{
        mlt_tractor_s, mlt_service_s, mlt_frame_s,
        mlt_tractor_new, mlt_tractor_close,
        mlt_tractor_connect, mlt_tractor_set_track,
        mlt_tractor_field, mlt_tractor_properties,
        mlt_field_plant_transition,
        mlt_properties_set_data, mlt_properties_get_int,
        mlt_properties_set_int,
        mlt_service_get_frame,
    };
}
