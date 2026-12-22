//! A simulated CH9143 on its USB port. With its AT switch off it is a wire: TXD
//! and RXD are joined, so data comes back. With the switch on it answers AT
//! commands and nothing else. The one behind `sim://ch9143` has somebody at the
//! switch who sets it as needed: a line that starts with `AT` is a command.
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Off,
    On,
    AsNeeded,
}

struct Chip {
    power: String,
    interval: String,
    uart: String,
}

impl Chip {
    fn answer(&mut self, line: &str) -> String {
        const DONE: &str = "OK\r\n";
        let value = |v: &str| format!("{v}\r\n{DONE}");
        let refused = |code: &str| format!("\r\nERR:{code}\r\n");
        if line == "AT..." {
            return DONE.into();
        }
        if let Some(name) = line.strip_suffix('?') {
            return match name {
                "AT+MAC" => value("05:DF:39:4C:99:B4"),
                "AT+CCADD" => value("00:00:00:00:00:00"),
                "AT+CONNINTER" => value(&self.interval),
                "AT+TPL" => value(&self.power),
                "AT+UART" => value(&self.uart),
                "AT+LSICALI" | "AT+RFCALI" => value("2,7,5000"),
                _ => refused("03"),
            };
        }
        match line.split_once('=') {
            Some(("AT+TPL", n)) if matches!(n.as_bytes(), [b'0'..=b'7']) => self.power = n.into(),
            Some(("AT+CONNINTER", range)) if range.contains('-') => self.interval = range.into(),
            Some(("AT+UART", settings)) if settings.split(',').count() == 5 => self.uart = settings.into(),
            Some(_) => return refused("02"),
            None => return refused("03"),
        }
        DONE.into()
    }
}

pub fn connect(switch: Switch) -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(16_384);
    tokio::spawn(async move {
        let mut chip = Chip {
            power: "0".into(),
            interval: "6-16".into(),
            uart: "115200,8,1,0,50".into(),
        };
        let mut chunk = [0u8; 4096];
        while let Ok(n @ 1..) = peer.read(&mut chunk).await {
            let data = &chunk[..n];
            let line = std::str::from_utf8(data)
                .ok()
                .and_then(|text| text.strip_suffix("\r\n"));
            let answer = match (switch, line) {
                (Switch::Off, _) => data.to_vec(),
                (_, Some(line)) if line.starts_with("AT") => chip.answer(line).into_bytes(),
                (Switch::On, _) => continue,
                (Switch::AsNeeded, _) => data.to_vec(),
            };
            if peer.write_all(&answer).await.is_err() {
                return;
            }
        }
    });
    Box::new(host)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hwmcp_protocol::ch9143::Facade;
    use hwmcp_transport::Transport;

    use super::*;

    async fn error(f: &mut Facade) -> Option<String> {
        f.write_message(b"SYST:ERR?").await.unwrap();
        let text = String::from_utf8(f.read_message(Duration::ZERO).await.unwrap()).unwrap();
        (!text.starts_with("0,")).then_some(text)
    }

    async fn send(f: &mut Facade, message: &str) -> Option<String> {
        f.write_message(message.as_bytes()).await.unwrap();
        error(f).await
    }

    async fn ask(f: &mut Facade, message: &str) -> String {
        f.write_message(message.as_bytes()).await.unwrap();
        match f.read_message(Duration::ZERO).await {
            Ok(answer) => String::from_utf8(answer).unwrap(),
            Err(_) => panic!("{message}: {:?}", error(f).await),
        }
    }

    #[tokio::test]
    async fn with_the_switch_off_it_is_a_wire() {
        let mut f = Facade::new(connect(Switch::Off));
        assert_eq!(send(&mut f, "DATA:WRITE 6869FF").await, None);
        let read = ask(&mut f, "DATA:READ? 10 20").await;
        assert!(read.contains("\"count\":3") && read.contains("6869FF"), "{read}");
        // No AT command is sent before the chip has answered the test.
        let refused = send(&mut f, "AT:INFO?").await.unwrap();
        assert!(refused.contains("at.test"), "{refused}");
        assert!(ask(&mut f, "DATA:READ? 10 20").await.contains("\"count\":0"));
        // Its own test coming back is not an answer.
        assert_eq!(ask(&mut f, "AT:TEST?").await, "OFF");
        assert!(send(&mut f, "AT:POWER 3").await.is_some());
    }

    #[tokio::test]
    async fn with_the_switch_on_it_takes_commands_and_no_data() {
        let mut f = Facade::new(connect(Switch::On));
        assert_eq!(ask(&mut f, "AT:TEST?").await, "ON");
        assert_eq!(send(&mut f, "AT:POWER -8").await, None);
        assert_eq!(send(&mut f, "AT:INTERVAL 6 160").await, None);
        assert_eq!(send(&mut f, "AT:UART 9600 8O1 20").await, None);
        let info = ask(&mut f, "AT:INFO?").await;
        for part in [
            "\"power_dbm\":-8",
            "\"interval\":\"6-160\"",
            "\"format\":\"8O1\"",
            "\"address\":\"B4:99:4C:39:DF:05\"",
            "\"connected_to\":null",
        ] {
            assert!(info.contains(part), "{part} in {info}");
        }
        assert!(send(&mut f, "DATA:WRITE 00")
            .await
            .unwrap()
            .contains("AT switch off"));
    }
}
