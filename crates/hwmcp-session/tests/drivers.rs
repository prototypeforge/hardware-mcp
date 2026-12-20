//! Conformance: every driver in the library is exercised end to end against a
//! scripted instrument built from its own descriptor. Adding a descriptor to
//! `drivers/` automatically puts it under test here.

use hwmcp_driver::Registry;
use hwmcp_session::{Policy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};

#[tokio::test]
async fn every_driver_measures_every_quantity_it_declares() {
    let registry = Registry::builtin().unwrap();
    let drivers = registry.drivers().to_vec();
    let manager = SessionManager::new(registry, Policy::default());
    let mut checked = 0;

    for driver in drivers {
        for (n, example) in driver.idn_examples.iter().enumerate() {
            let mut instrument = Scripted::new(example);
            for measure in &driver.measures {
                instrument = instrument.reply(&measure.query, "+1.25000000E+00");
            }
            let log = instrument.log();
            let alias = format!("dut-{checked}-{n}");
            let info = manager
                .connect_transport(
                    "test://scripted",
                    Box::new(SimTransport::new(Box::new(instrument))),
                    Some(&alias),
                )
                .await
                .unwrap();
            assert_eq!(info.driver, driver.id, "{example:?}");
            assert_eq!(info.quantities, driver.quantities());

            for measure in &driver.measures {
                let reading = manager
                    .measure(&alias, &measure.quantity)
                    .await
                    .unwrap_or_else(|e| panic!("{}: {}: {e}", driver.id, measure.quantity));
                assert_eq!(reading.value, Some(1.25));
                assert_eq!(reading.unit, measure.unit);
                assert_eq!(reading.quantity, measure.quantity);
            }
            // The instrument saw exactly the declared queries, verbatim and in order.
            let sent = log.lock().unwrap().clone();
            let declared: Vec<_> = driver.measures.iter().map(|m| m.query.clone()).collect();
            assert_eq!(sent, declared, "{}", driver.id);
            manager.disconnect(&alias).await.unwrap();
            checked += 1;
        }
    }
    assert!(checked >= 2, "expected the library to contain testable drivers");
}

#[tokio::test]
async fn simulator_implements_everything_its_driver_declares() {
    // The simulated DMM and its descriptor are maintained separately; keep them in step.
    let manager = SessionManager::new(Registry::builtin().unwrap(), Policy::default());
    let info = manager.connect("sim://dmm", None).await.unwrap();
    assert!(!info.quantities.is_empty());
    for quantity in &info.quantities {
        let reading = manager
            .measure(&info.alias, quantity)
            .await
            .unwrap_or_else(|e| panic!("{quantity}: {e}"));
        assert!(reading.value.is_some(), "{quantity}");
    }
}
