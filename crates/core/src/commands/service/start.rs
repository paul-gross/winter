//! `service start`: `service up` under a second name.

use crate::registry::Registration;

pub(crate) const REGISTRATION: Registration = Registration::Alias { of: "up" };
