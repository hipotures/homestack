//! Services an application repository declares in `.homestack/*.yaml`
//! (manifest schema 1): the parser, their discovery on GitHub, and their
//! containers in Proxmox, which alone record what HomeStack deployed.

pub mod deploy;
pub mod dns;
pub mod draft;
pub mod github;
pub mod homestack_update;
mod host_dbus;
pub mod instance;
pub mod lifecycle;
pub mod manifest;
pub mod migrate;
pub mod public_dns;
mod removal;
mod root_image;
mod telegram;
pub mod update;

pub mod schema3;
pub mod selections;
