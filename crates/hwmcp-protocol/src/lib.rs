//! Protocol codecs: SCPI / IEEE 488.2 text messaging, and adapters that let
//! Modbus and serial-shell instruments be driven through the same model.

pub mod bpio;
pub mod ccdebugger;
pub mod ch9143;
pub mod dps150;
pub mod fnb58;
pub mod ft4232h;
pub mod fx2logic;
pub mod modbus;
pub mod nanovna2;
pub mod robotell;
pub mod rtlsdr;
pub mod saleae;
pub mod scpi;
pub mod shell;
pub mod ubertooth;
pub mod weact;
