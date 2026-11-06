use gpui_kit::{AssetSource, Result, SharedString, assets::icon_assets};
use std::borrow::Cow;

// Lucide icons beyond the GPUI Kit component set. Only the listed SVGs are embedded.
icon_assets!(
    ExtraIcons,
    [
        Activity,
        BatteryCharging,
        Bug,
        Cable,
        CircleDot,
        CircleQuestionMark,
        CircleStop,
        ClipboardCopy,
        Download,
        ExternalLink,
        Eye,
        Film,
        FolderOpen,
        Footprints,
        Gamepad2,
        Gauge,
        Glasses,
        Hand,
        Headset,
        Hourglass,
        House,
        Lightbulb,
        Link,
        MessageCircle,
        Monitor,
        Pencil,
        PersonStanding,
        Play,
        Power,
        RadioTower,
        RefreshCw,
        RotateCw,
        ScanFace,
        ScrollText,
        ShieldCheck,
        SlidersHorizontal,
        Smartphone,
        Sparkles,
        Trash,
        TriangleAlert,
        Unlink,
        Usb,
        Volume2,
        Wifi,
        WifiOff,
        Wrench,
        Zap,
    ]
);

/// Line art of devices, monochrome so `svg()` can tint it with the text color.
const DEVICE_ART: &[(&str, &[u8])] = &[
    (
        "devices/generic-headset.svg",
        include_bytes!("../../resources/devices/generic-headset.svg"),
    ),
    (
        "devices/pico-4-enterprise.svg",
        include_bytes!("../../resources/devices/pico-4-enterprise.svg"),
    ),
    (
        "devices/pico-4-controller-left.svg",
        include_bytes!("../../resources/devices/pico-4-controller-left.svg"),
    ),
    (
        "devices/pico-4-controller-right.svg",
        include_bytes!("../../resources/devices/pico-4-controller-right.svg"),
    ),
];

pub struct DashboardAssets;

impl AssetSource for DashboardAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = DEVICE_ART.iter().find(|(art_path, _)| *art_path == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }

        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.extend(
            DEVICE_ART
                .iter()
                .filter(|(art_path, _)| art_path.starts_with(path))
                .map(|(art_path, _)| SharedString::from(*art_path)),
        );
        paths.sort();
        paths.dedup();

        Ok(paths)
    }
}
