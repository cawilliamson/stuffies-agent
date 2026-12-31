//! the encrypted tcp transport: who is let in, who is refused, and what a client pins.

use std::net::SocketAddr;
use std::sync::Arc;

use sa_core::dispatcher::Dispatcher;
use sa_transport::Identity;

use crate::world::Spec;

/// a listener over this scenario's daemon, admitting exactly the device keys in `allowed`.
fn bound(
    world: &mut Spec,
    allowed: &[String],
) -> (SocketAddr, Arc<stuffies_agent_daemon::tcp::Listener>) {
    let root = world.ensure_dir();
    let devices = root.join("authorized_devices");
    std::fs::write(&devices, allowed.join("\n")).expect("write allowlist");
    let listener = Arc::new(
        stuffies_agent_daemon::tcp::bind(
            "127.0.0.1:0".parse().expect("loopback address"),
            &root.join("identity.key"),
            &devices,
        )
        .expect("bind the tcp listener"),
    );
    let addr = listener.local_addr().expect("bound address");
    let manager = world.ensure_manager();
    let dispatcher = Arc::new(Dispatcher::new(Arc::clone(&manager)));
    let accepting = Arc::clone(&listener);
    tokio::spawn(async move {
        while accepting
            .accept(Arc::clone(&dispatcher), Arc::clone(&manager))
            .await
            .is_ok()
        {}
    });
    (addr, listener)
}

/// the daemon's public key as the bytes a client pins.
fn pinned(listener: &stuffies_agent_daemon::tcp::Listener) -> Vec<u8> {
    sa_transport::from_hex(&listener.public_hex()).expect("the public key is hex")
}

/// connects as `device`, pins `key`, and reports how far it got.
async fn reach(addr: SocketAddr, device: &Identity, key: &[u8]) -> String {
    let outcome = match sa_client::Client::connect_tcp(&addr.to_string(), device, key).await {
        Ok(mut client) => match client.handshake("spec").await {
            Ok(_) => match client.ping().await {
                Ok(ping) => return format!("served:{}", ping.version),
                Err(err) => err.to_string(),
            },
            Err(err) => err.to_string(),
        },
        Err(err) => err.to_string(),
    };
    outcome
}

pub(crate) async fn a_named_device_connects(world: &mut Spec) {
    let device = Identity::generate().expect("device identity");
    let (addr, listener) = bound(world, &[device.public_hex()]);
    world.rendered = Some(reach(addr, &device, &pinned(&listener)).await);
}

pub(crate) fn the_named_device_is_served(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert!(
        rendered.starts_with("served:"),
        "an allowed device was not served: {rendered}"
    );
}

pub(crate) async fn an_unknown_device_connects(world: &mut Spec) {
    let stranger = Identity::generate().expect("device identity");
    let (addr, listener) = bound(world, &[]);
    world.rendered = Some(reach(addr, &stranger, &pinned(&listener)).await);
}

pub(crate) fn the_unknown_device_is_refused(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert!(
        !rendered.starts_with("served"),
        "a device the allowlist does not name was served: {rendered}"
    );
    assert!(
        rendered.contains("UnknownCA") || rendered.contains("closed"),
        "the refusal is the handshake, not something else: {rendered}"
    );
}

pub(crate) async fn a_client_pins_another_key(world: &mut Spec) {
    let device = Identity::generate().expect("device identity");
    let other = Identity::generate().expect("another daemon identity");
    let (addr, _listener) = bound(world, &[device.public_hex()]);
    world.rendered = Some(reach(addr, &device, other.public()).await);
}

pub(crate) fn the_client_refuses_the_daemon(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert!(
        !rendered.starts_with("served"),
        "a daemon whose key did not match the pin was served: {rendered}"
    );
    assert!(
        rendered.contains("UnknownIssuer"),
        "the refusal is the pin, not a missing peer: {rendered}"
    );
}

pub(crate) fn a_daemon_is_started_twice(world: &mut Spec) {
    let root = world.ensure_dir();
    let devices = root.join("authorized_devices");
    std::fs::write(&devices, "").expect("write allowlist");
    let identity = root.join("identity.key");
    let first = stuffies_agent_daemon::tcp::bind(
        "127.0.0.1:0".parse().expect("loopback address"),
        &identity,
        &devices,
    )
    .expect("first bind");
    let key = first.public_hex();
    drop(first);
    let second = stuffies_agent_daemon::tcp::bind(
        "127.0.0.1:0".parse().expect("loopback address"),
        &identity,
        &devices,
    )
    .expect("second bind");
    world.rendered = Some(format!("{}:{}", key == second.public_hex(), key.len()));
}

pub(crate) fn the_pin_survives_a_restart(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert!(
        rendered.starts_with("true:"),
        "the identity changed between starts: {rendered}"
    );
}

// ---- the scenarios, as tests ----

/// A named device is served over the encrypted tcp listener
///
/// Requirement: Encrypted remote transport
/// The daemon SHALL serve the same protocol over tcp with tls 1.3 and raw public key identity when
/// `daemon.listen` names an address. A connection SHALL be admitted only when the client's key is named
/// in the allowlist file, and a client SHALL refuse a daemon whose key is not the one it pinned. A
/// refused peer SHALL never reach the dispatcher.
#[tokio::test(flavor = "multi_thread")]
async fn a_named_device_is_served_over_the_encrypted_listener() {
    let mut world = crate::world::Spec::default();
    crate::remote::a_named_device_connects(&mut world).await;
    crate::remote::the_named_device_is_served(&mut world);
}

/// A device the allowlist does not name is refused
///
/// Requirement: Encrypted remote transport
/// The daemon SHALL serve the same protocol over tcp with tls 1.3 and raw public key identity when
/// `daemon.listen` names an address. A connection SHALL be admitted only when the client's key is named
/// in the allowlist file, and a client SHALL refuse a daemon whose key is not the one it pinned. A
/// refused peer SHALL never reach the dispatcher.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_the_allowlist_does_not_name_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::remote::an_unknown_device_connects(&mut world).await;
    crate::remote::the_unknown_device_is_refused(&mut world);
}

/// A client refuses a daemon it did not pin
///
/// Requirement: Encrypted remote transport
/// The daemon SHALL serve the same protocol over tcp with tls 1.3 and raw public key identity when
/// `daemon.listen` names an address. A connection SHALL be admitted only when the client's key is named
/// in the allowlist file, and a client SHALL refuse a daemon whose key is not the one it pinned. A
/// refused peer SHALL never reach the dispatcher.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_refuses_a_daemon_it_did_not_pin() {
    let mut world = crate::world::Spec::default();
    crate::remote::a_client_pins_another_key(&mut world).await;
    crate::remote::the_client_refuses_the_daemon(&mut world);
}

/// The daemon key survives a restart
///
/// Requirement: Encrypted remote transport
/// The daemon SHALL serve the same protocol over tcp with tls 1.3 and raw public key identity when
/// `daemon.listen` names an address. A connection SHALL be admitted only when the client's key is named
/// in the allowlist file, and a client SHALL refuse a daemon whose key is not the one it pinned. A
/// refused peer SHALL never reach the dispatcher.
#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_key_survives_a_restart() {
    let mut world = crate::world::Spec::default();
    crate::remote::a_daemon_is_started_twice(&mut world);
    crate::remote::the_pin_survives_a_restart(&mut world);
}
