//! Build the component world of heap tests over the store's pager world.

pub mod fixture;
pub mod history;
#[cfg(not(test))]
mod instances;
pub mod recovery;
pub mod rows;

#[cfg(test)]
pub use adtb_testkit::process::finished;

/// Returns the default simulator configuration with 512-byte sectors, where a write lost at a
/// crash is lost torn half the time.
pub fn crash_config() -> adtb_sim::Config {
    adtb_sim::Config {
        faults: adtb_sys::runtime::Faults {
            torn_p: 0.5,
            ..adtb_sys::runtime::Faults::none(512)
        },
        ..adtb_sim::Config::default()
    }
}
