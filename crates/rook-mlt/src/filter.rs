//! MLT filter — effects applied to producers or tracks.

use crate::MltPtr;

pub struct Filter {
    pub(crate) inner: MltPtr<ffi::mlt_filter_s>,
}

impl Filter {
    /// Create a new filter by service name (e.g., "greyscale", "volume", "avfilter.colorbalance").
    pub fn new(_profile: &super::profile::Profile, _service: &str) -> Result<Self, crate::MltError> {
        #[cfg(feature = "system-mlt")]
        {
            let c_service = std::ffi::CString::new(_service)
                .map_err(|_| crate::MltError::Generic("invalid filter service name"))?;
            let ptr = unsafe {
                ffi::mlt_factory_filter(_profile.as_ptr(), c_service.as_ptr(), std::ptr::null())
            };
            if ptr.is_null() {
                return Err(crate::MltError::FilterCreationFailed(_service.to_string()));
            }
            Ok(Self { inner: MltPtr { ptr } })
        }
        #[cfg(not(feature = "system-mlt"))]
        {
            let _ = (_profile, _service);
            Err(crate::MltError::NotInitialized)
        }
    }

    /// Set a property on this filter (string value).
    pub fn set(&self, key: &str, value: &str) {
        #[cfg(feature = "system-mlt")]
        {
            if let (Ok(c_key), Ok(c_val)) =
                (std::ffi::CString::new(key), std::ffi::CString::new(value))
            {
                unsafe {
                    let props = ffi::mlt_filter_properties(self.inner.ptr);
                    ffi::mlt_properties_set(props, c_key.as_ptr(), c_val.as_ptr());
                }
            }
        }
        #[cfg(not(feature = "system-mlt"))]
        let _ = (key, value);
    }

    /// Set a numeric property on this filter.
    pub fn set_double(&self, key: &str, value: f64) {
        #[cfg(feature = "system-mlt")]
        {
            if let Ok(c_key) = std::ffi::CString::new(key) {
                unsafe {
                    let props = ffi::mlt_filter_properties(self.inner.ptr);
                    ffi::mlt_properties_set_double(props, c_key.as_ptr(), value);
                }
            }
        }
        #[cfg(not(feature = "system-mlt"))]
        let _ = (key, value);
    }

    /// Set an integer property on this filter.
    pub fn set_int(&self, key: &str, value: i32) {
        #[cfg(feature = "system-mlt")]
        {
            if let Ok(c_key) = std::ffi::CString::new(key) {
                unsafe {
                    let props = ffi::mlt_filter_properties(self.inner.ptr);
                    ffi::mlt_properties_set_int(props, c_key.as_ptr(), value);
                }
            }
        }
        #[cfg(not(feature = "system-mlt"))]
        let _ = (key, value);
    }

    /// Get the filter's properties for inspection / dynamic UI.
    /// Returns a list of (name, current_value_string) pairs for human-visible
    /// properties (skips internal MLT metadata like "mlt_service", "mlt_type", etc.).
    pub fn list_properties(&self) -> Vec<(String, String)> {
        #[cfg(feature = "system-mlt")]
        {
            let mut props = Vec::new();
            unsafe {
                let p = ffi::mlt_filter_properties(self.inner.ptr);
                if p.is_null() {
                    return props;
                }
                let count = ffi::mlt_properties_count(p);
                for i in 0..count {
                    let name_ptr = ffi::mlt_properties_get_name(p, i);
                    if name_ptr.is_null() {
                        continue;
                    }
                    let name = std::ffi::CStr::from_ptr(name_ptr).to_string_lossy().into_owned();
                    // Skip internal MLT metadata
                    if name.starts_with("mlt_") || name == "resource" || name == "_profile" {
                        continue;
                    }
                    let value_ptr = ffi::mlt_properties_get_value(p, i);
                    let value = if value_ptr.is_null() {
                        String::new()
                    } else {
                        std::ffi::CStr::from_ptr(value_ptr).to_string_lossy().into_owned()
                    };
                    // Only keep properties with meaningful values
                    if !value.is_empty() && value != "NULL" {
                        props.push((name, value));
                    }
                }
            }
            props
        }
        #[cfg(not(feature = "system-mlt"))]
        {
            Vec::new()
        }
    }

    /// Get the raw filter pointer.
    pub(crate) fn as_ptr(&self) -> *mut ffi::mlt_filter_s {
        self.inner.ptr
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        #[cfg(feature = "system-mlt")]
        unsafe { ffi::mlt_filter_close(self.inner.ptr); }
    }
}

unsafe impl Send for Filter {}
unsafe impl Sync for Filter {}

#[cfg(not(feature = "system-mlt"))]
mod ffi {
    pub struct mlt_filter_s { _private: [u8; 0] }
}

#[cfg(feature = "system-mlt")]
mod ffi {
    pub use mlt_sys::{
        mlt_filter_s, mlt_filter_close,
        mlt_factory_filter,
        mlt_filter_properties,
        mlt_properties_set, mlt_properties_set_double, mlt_properties_set_int,
        mlt_properties_count, mlt_properties_get_name, mlt_properties_get_value,
    };
}
