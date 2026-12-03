// SPDX-License-Identifier: AGPL-3.0-only
//! Icons: gpui-component's default set plus the few Lucide icons the pages
//! add. Only the named SVGs are embedded, not the whole catalog.

use std::borrow::Cow;

use anyhow::Result;
use gpui::{AssetSource, SharedString};

gpui_kit_assets::icon_assets!(
    ExtraIcons,
    [
        Gamepad2,
        Server,
        Activity,
        Power,
        Clock,
        Download,
        Smartphone,
        ArrowLeftRight,
        Monitor,
        WifiOff,
        TimerOff,
        Lightbulb,
        Trash
    ]
);

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(data) = ExtraIcons.load(path)? {
            return Ok(Some(data));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = ExtraIcons.list(path)?;
        all.extend(gpui_kit_assets::Assets.list(path)?);
        all.sort();
        all.dedup();
        Ok(all)
    }
}
