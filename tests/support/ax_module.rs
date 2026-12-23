#![cfg(target_os = "macos")]
use burnos::platform::ax::*;
use AxAttr as A;
use AxAttrValue as V;
use AxError as E;
use ReadPolicy::{IncludePublicValue as Values, PublicMetadataOnly as Public};
use TextEntryMode::{ReplaceAll, ReplaceSelection};
use burnos::desktop::{Backend, Bounds, Button, Command, Desktop, Shortcut};
include!("ax.rs");
