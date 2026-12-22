#![forbid(unsafe_code)]

pub mod api;
pub mod bundle;
pub mod config;
pub mod local_run;
pub mod mcp;
pub mod update;

/// The billing page of the dashboard. All billing changes happen there, in the browser.
pub const BILLING_PAGE_URL: &str = "https://verdict.build/dashboard/billing";
/// The same text that the API gives for a billing change while paid plans are closed.
pub const PAID_PLANS_CLOSED: &str = "Paid plans are not available yet.";
