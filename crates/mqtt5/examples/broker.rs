use pi_mqtt5::*;
fn main() -> std::io::Result<()> {
    let tls = match (std::env::var("MQTT_CERT"), std::env::var("MQTT_KEY")) {
        (Ok(c), Ok(k)) => Some(TlsConfig::new_server(
            "", false, &c, &k, "", "", "", 256, false, "",
        )?),
        (Err(_), Err(_)) => None,
        _ => {
            return Err(std::io::Error::other(
                "both MQTT_CERT and MQTT_KEY required",
            ));
        }
    };
    let _server = Server::bind(
        Broker::default(),
        Listeners {
            ip: "127.0.0.1".parse().unwrap(),
            tcp: Some(1883),
            ws: Some(8083),
            tls,
        },
    )?;
    println!("MQTT listening on localhost TCP 1883 and WebSocket 8083. Press Enter to stop.");
    std::io::stdin().read_line(&mut String::new())?;
    Ok(())
}
