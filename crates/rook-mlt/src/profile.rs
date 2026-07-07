//! MLT profile — frame rate, resolution, sample rate, aspect ratio.

use crate::{MltError, MltPtr};

/// An MLT profile describing the output canvas and timing.
pub struct Profile {
    pub(crate) inner: MltPtr<ffi::mlt_profile_s>,
}

impl Profile {
    /// Create a profile from a preset name. Tries multiple naming conventions
    /// to handle differences between brew, apt, and source MLT installations.
    /// Common names: "hd1080_24", "atsc_1080p_24", "square_1080p_24", etc.
    pub fn from_preset(preset: &str) -> Result<Self, MltError> {
        #[cfg(feature = "system-mlt")]
        {
            // Try the exact preset first, then common alternate namings
            let mut candidates = vec![preset.to_string()];
            // Map common short names to longer ones
            match preset {
                "hd1080_24" | "1080p24" => {
                    candidates.extend_from_slice(&[
                        "atsc_1080p_2398".into(),
                        "atsc_1080p_24".into(),
                        "square_1080p_24".into(),
                        "1080p_24".into(),
                    ]);
                }
                "hd1080_30" | "1080p30" => {
                    candidates.extend_from_slice(&["atsc_1080p_2997".into(), "square_1080p_30".into()]);
                }
                "hd720_30" | "720p30" => {
                    candidates.extend_from_slice(&["atsc_720p_2997".into(), "square_720p_30".into()]);
                }
                _ => {}
            }
            for name in &candidates {
                let c_preset = std::ffi::CString::new(name.as_str())
                    .map_err(|_| MltError::InvalidProfile(name.clone()))?;
                let ptr = unsafe { ffi::mlt_profile_init(c_preset.as_ptr()) };
                if !ptr.is_null() {
                    // Verify this is a real profile by checking width > 0
                    // mlt_profile is a mlt_properties under the hood
                    let w_key = std::ffi::CString::new("width").unwrap();
                    let w = unsafe {
                        ffi::mlt_properties_get_int(
                            ptr as *mut ffi::mlt_properties_s,
                            w_key.as_ptr(),
                        )
                    };
                    if w > 0 {
                        return Ok(Self { inner: MltPtr { ptr } });
                    }
                    // Bogus profile — close and try next
                    unsafe { ffi::mlt_profile_close(ptr); }
                }
            }
            Err(MltError::InvalidProfile(preset.to_string()))
        }
        #[cfg(not(feature = "system-mlt"))]
        {
            let _ = preset;
            Err(MltError::NotInitialized)
        }
    }

    pub fn frame_rate_num(&self) -> i32 {
        if cfg!(feature = "system-mlt") {
            self.get_int("frame_rate_num").unwrap_or(24)
        } else {
            24
        }
    }
    pub fn frame_rate_den(&self) -> i32 {
        if cfg!(feature = "system-mlt") {
            self.get_int("frame_rate_den").unwrap_or(1)
        } else {
            1
        }
    }
    pub fn width(&self) -> i32 {
        if cfg!(feature = "system-mlt") {
            self.get_int("width").unwrap_or(1920)
        } else {
            1920
        }
    }
    pub fn height(&self) -> i32 {
        if cfg!(feature = "system-mlt") {
            self.get_int("height").unwrap_or(1080)
        } else {
            1080
        }
    }
    pub fn sample_rate(&self) -> i32 { 48000 }

    /// Read an integer property from the profile's property set.
    /// MLT profiles are properties objects under the hood.
    #[allow(unused_variables)]
    fn get_int(&self, key: &str) -> Option<i32> {
        #[cfg(feature = "system-mlt")]
        {
            let c_key = std::ffi::CString::new(key).ok()?;
            let val = unsafe {
                ffi::mlt_properties_get_int(
                    self.inner.ptr as *mut ffi::mlt_properties_s,
                    c_key.as_ptr(),
                )
            };
            Some(val)
        }
        #[cfg(not(feature = "system-mlt"))]
        {
            let _ = key;
            None
        }
    }

    pub(crate) fn as_ptr(&self) -> *mut ffi::mlt_profile_s {
        self.inner.ptr
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        #[cfg(feature = "system-mlt")]
        unsafe { ffi::mlt_profile_close(self.inner.ptr); }
    }
}

// MLT profiles are thread-safe for reading
unsafe impl Send for Profile {}
unsafe impl Sync for Profile {}

#[cfg(not(feature = "system-mlt"))]
mod ffi {
    #[allow(non_camel_case_types)]
    pub struct mlt_profile_s { _private: [u8; 0] }
    #[allow(non_camel_case_types)]
    pub struct mlt_properties_s { _private: [u8; 0] }
}

#[cfg(feature = "system-mlt")]
mod ffi {
    pub use mlt_sys::{
        mlt_profile_s, mlt_properties_s,
        mlt_profile_init, mlt_profile_close,
        mlt_properties_get_int,
    };
}
