//! The system's keyring, where the app keeps secrets under its own name:
//! the Secret Service on Linux (as GPUI builds it), the platform's
//! credentials elsewhere. Each [`Item`] is one entry holding one value.

use gpui::{App, Task};

/// An entry the app keeps in the keyring.
#[derive(Debug, Clone, Copy)]
pub struct Item {
    /// What the keyring shows for it.
    pub label: &'static str,
    /// What tells it from the app's other entries.
    pub kind: &'static str,
    /// Its address in the platform's credentials, where there's no Secret Service.
    #[cfg_attr(any(target_os = "linux", target_os = "freebsd"), allow(dead_code))]
    pub url: &'static str,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod system {
    use gpui::AppContext as _;

    use super::{App, Item, Task};

    fn attributes(item: Item) -> [(&'static str, &'static str); 2] {
        [("application", "agent-hub"), ("kind", item.kind)]
    }

    pub fn read(item: Item, cx: &App) -> Task<anyhow::Result<Option<Vec<u8>>>> {
        cx.background_spawn(async move {
            let keyring = oo7::Keyring::new().await?;
            keyring.unlock().await?;
            let Some(found) = keyring.search_items(&attributes(item)).await?.into_iter().next() else {
                return Ok(None);
            };
            found.unlock().await?;
            Ok(Some(found.secret().await?.to_vec()))
        })
    }

    pub fn write(item: Item, bytes: Vec<u8>, cx: &App) -> Task<anyhow::Result<()>> {
        cx.background_spawn(async move {
            let keyring = oo7::Keyring::new().await?;
            keyring.unlock().await?;
            keyring.create_item(item.label, &attributes(item), bytes, true).await?;
            Ok(())
        })
    }

    pub fn delete(item: Item, cx: &App) -> Task<anyhow::Result<()>> {
        cx.background_spawn(async move {
            let keyring = oo7::Keyring::new().await?;
            keyring.unlock().await?;
            keyring.delete(&attributes(item)).await?;
            Ok(())
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
mod system {
    use gpui::AppContext as _;

    use super::{App, Item, Task};

    pub fn read(item: Item, cx: &App) -> Task<anyhow::Result<Option<Vec<u8>>>> {
        let read = cx.read_credentials(item.url);
        cx.background_spawn(async move { Ok(read.await?.map(|(_, bytes)| bytes)) })
    }

    pub fn write(item: Item, bytes: Vec<u8>, cx: &App) -> Task<anyhow::Result<()>> {
        cx.write_credentials(item.url, item.kind, &bytes)
    }

    pub fn delete(item: Item, cx: &App) -> Task<anyhow::Result<()>> {
        cx.delete_credentials(item.url)
    }
}

/// The value of `item`, if it has one.
pub fn read(item: Item, cx: &App) -> Task<anyhow::Result<Option<Vec<u8>>>> {
    system::read(item, cx)
}

/// Gives `item` the value `bytes`, in place of the one it had.
pub fn write(item: Item, bytes: &[u8], cx: &App) -> Task<anyhow::Result<()>> {
    system::write(item, bytes.to_vec(), cx)
}

/// Removes `item` from the keyring.
pub fn delete(item: Item, cx: &App) -> Task<anyhow::Result<()>> {
    system::delete(item, cx)
}
