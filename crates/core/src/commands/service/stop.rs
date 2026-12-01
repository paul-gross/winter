//! `service stop`: `service down` under a second name.

use crate::registry::Registration;

pub(crate) const REGISTRATION: Registration = Registration::Alias { of: "down" };
