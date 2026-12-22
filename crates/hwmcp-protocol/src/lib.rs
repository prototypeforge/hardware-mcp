//! Protocol codecs: SCPI / IEEE 488.2 text messaging, and adapters that let
//! Modbus and serial-shell instruments be driven through the same model. The protocol of a single device
//! lives with that device, in `hwmcp-devices`.

pub mod modbus;
pub mod scpi;
pub mod shell;
