//! Structured session cards with authorized access to workspace review.
pub use agistack_deliverables_contracts::{
    DeliverableDto as DeliverableItem, DELIVERABLES_PLUGIN_ID, PRESENT_DELIVERABLE_TOOL,
};

mod guest;
mod remote_fs;

#[cfg(feature = "in-host")]
mod native;
#[cfg(feature = "in-host")]
mod review;
#[cfg(feature = "in-host")]
mod service;
#[cfg(feature = "in-host")]
pub use guest::DeliverablesWasmFactory;
#[cfg(feature = "in-host")]
pub use native::{DeliverablesFactory, DeliverablesPlugin};
#[cfg(feature = "in-host")]
pub use review::FixedWorkspaceReview;
#[cfg(feature = "in-host")]
pub use service::{DeliverableStore, DeliverablesService, DeliverablesTools};
