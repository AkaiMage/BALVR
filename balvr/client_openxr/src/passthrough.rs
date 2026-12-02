use crate::extra_extensions::{PassthroughFB, PassthroughHTC};
use balvr_common::anyhow::{Result, bail};
use balvr_system_info::Platform;
use openxr::{self as xr};
use std::{marker::PhantomData, ops::Deref, ptr};

enum PassthroughBackend {
    Fb(PassthroughFB),
    Htc(PassthroughHTC),
}

pub struct PassthroughLayer<'a> {
    backend: PassthroughBackend,
    _marker: PhantomData<&'a ()>,
}

impl PassthroughLayer<'_> {
    pub fn new(session: &xr::Session<xr::Vulkan>, platform: Platform) -> Result<Self> {
        let exts = session.instance().exts();
        let backend = if exts.fb_passthrough.is_some() {
            PassthroughBackend::Fb(PassthroughFB::new(session, platform)?)
        } else if exts.htc_passthrough.is_some() {
            PassthroughBackend::Htc(PassthroughHTC::new(session)?)
        } else {
            bail!("No passthrough extension available");
        };

        Ok(Self {
            backend,
            _marker: PhantomData,
        })
    }

    /// The runtime has a passthrough extension this layer can use.
    pub fn supported(session: &xr::Session<xr::Vulkan>) -> bool {
        let exts = session.instance().exts();
        exts.fb_passthrough.is_some() || exts.htc_passthrough.is_some()
    }
}

impl<'a> Deref for PassthroughLayer<'a> {
    type Target = xr::CompositionLayerBase<'a, xr::Vulkan>;

    fn deref(&self) -> &Self::Target {
        match &self.backend {
            PassthroughBackend::Fb(handle) => unsafe { &*ptr::from_ref(handle.layer()).cast() },
            PassthroughBackend::Htc(handle) => unsafe { &*ptr::from_ref(handle.layer()).cast() },
        }
    }
}
