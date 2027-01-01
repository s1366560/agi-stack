//! The workspace provider owns filesystem reads and subprocess dispatch.
mod changes;
mod folders;
mod inventory;
mod providers;
mod selection;
pub(crate) use agistack_bot_contracts::ports::{
    authorize, authorized_principal, error, text, FILE_GRANT, PUBLIC_HTTPS, REFERENCE,
    REFERENCE_GRANT, ROOT, WORKSPACE,
};
pub(crate) use providers::{reference, workspace};
