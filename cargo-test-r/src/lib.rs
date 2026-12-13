//! Internal library target used solely when `__internal-testing` is enabled
//! (for workspace verification crates such as `test-r-tear`).

#[cfg(feature = "__internal-testing")]
#[doc(hidden)]
#[allow(dead_code)]
pub mod events;
#[cfg(feature = "__internal-testing")]
#[doc(hidden)]
#[allow(dead_code)]
pub mod inspect_events;
#[cfg(feature = "__internal-testing")]
#[doc(hidden)]
#[allow(dead_code)]
pub mod run;
#[cfg(feature = "__internal-testing")]
#[doc(hidden)]
#[allow(dead_code)]
pub mod selection;
#[cfg(feature = "__internal-testing")]
#[doc(hidden)]
#[allow(dead_code)]
pub mod supervise;
