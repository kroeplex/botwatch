//! Reading what the runs wrote: an event's text fields.

use serde_json::Value;

/// The text of `event`'s field `name`, or nothing if it has none.
pub fn field<'event>(event: &'event Value, name: &str) -> &'event str {
    event[name].as_str().unwrap_or_default()
}
