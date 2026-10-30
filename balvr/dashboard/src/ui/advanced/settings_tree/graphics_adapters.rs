// DXGI adapter order matches CD3DRender::Initialize, which calls EnumAdapters.
// Skipping an entry would make the saved index point at a different card.

use std::sync::OnceLock;

pub fn graphics_adapters() -> Option<&'static [String]> {
    static ADAPTERS: OnceLock<Vec<String>> = OnceLock::new();
    let adapters = ADAPTERS.get_or_init(enumerate);
    if adapters.is_empty() {
        None
    } else {
        Some(adapters)
    }
}

#[cfg(windows)]
fn enumerate() -> Vec<String> {
    use windows::Win32::{
        Graphics::Dxgi::{CreateDXGIFactory, IDXGIFactory},
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    };

    unsafe {
        // The UI thread may already be initialized as STA. Ignore that result.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(factory) = CreateDXGIFactory::<IDXGIFactory>() else {
            return Vec::new();
        };

        let mut names = Vec::new();
        let mut index = 0u32;
        while let Ok(adapter) = factory.EnumAdapters(index) {
            let name = adapter
                .GetDesc()
                .ok()
                .map(|desc| wide_to_string(&desc.Description))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("Adapter {index}"));
            names.push(format!("{index}: {name}"));
            index += 1;
        }
        names
    }
}

#[cfg(windows)]
fn wide_to_string(wide: &[u16]) -> String {
    let end = wide
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

#[cfg(not(windows))]
fn enumerate() -> Vec<String> {
    Vec::new()
}
