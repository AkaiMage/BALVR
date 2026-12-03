//! `XR_EXT_debug_utils` state: object names, debug messengers, and session label stacks.

use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
};

use crate::xr_api as xr;

pub struct DebugMessengerRec {
    pub severities: u64,
    pub types: u64,
    pub callback: xr::pfn::DebugUtilsMessengerCallbackEXT,
    pub user_data: usize,
}

#[derive(Default)]
pub struct DebugUtilsState {
    pub object_names: HashMap<(i32, u64), String>,
    pub messengers: HashMap<u64, DebugMessengerRec>,
    pub session_labels: Vec<String>,
}

impl DebugUtilsState {
    pub fn set_object_name(&mut self, object_type: i32, object_handle: u64, name: Option<String>) {
        if let Some(name) = name {
            self.object_names.insert((object_type, object_handle), name);
        } else {
            self.object_names.remove(&(object_type, object_handle));
        }
    }

    pub fn push_label(&mut self, label: String) {
        if self.session_labels.len() < 64 {
            self.session_labels.push(label);
        }
    }

    pub fn pop_label(&mut self) {
        self.session_labels.pop();
    }

    /// Collects matching messenger callbacks so they can be invoked outside the runtime mutex.
    pub fn matching_messengers(
        &self,
        severity: u64,
        types: u64,
    ) -> Vec<(xr::pfn::DebugUtilsMessengerCallbackEXT, *mut c_void)> {
        self.messengers
            .values()
            .filter(|m| (m.severities & severity) != 0 && (m.types & types) != 0)
            .map(|m| (m.callback, m.user_data as *mut c_void))
            .collect()
    }

    /// Snapshots current session labels as owned C strings for callback invocation.
    pub fn session_label_cstrings(&self) -> Vec<CString> {
        self.session_labels
            .iter()
            .filter_map(|s| CString::new(s.as_str()).ok())
            .collect()
    }
}

pub unsafe fn cstr_opt(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(ToOwned::to_owned)
}
