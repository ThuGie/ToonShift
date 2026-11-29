use crate::{boxtalk, download, thermostat};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Boiler,
    Meters,
    Devices,
}

#[derive(Clone, Copy)]
pub struct HotWater {
    pub enabled: bool,
    pub target: i32,
    pub min: i32,
    pub max: i32,
}

pub struct Boiler {
    pub open_therm: bool,
    pub connected: bool,
    pub hot_water: Option<HotWater>,
}

#[derive(Clone)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub connected: Option<bool>,
    pub meter: bool,
    pub switch: bool,
    pub channels: Vec<MeterChannel>,
}

#[derive(Clone)]
pub struct MeterChannel {
    pub id: String,
    pub name: &'static str,
    pub flow: Option<f64>,
    pub total: Option<f64>,
    import_tariff: Option<u8>,
}

fn channel(entry: &Value, name: &'static str, flow: &str, total: &str) -> Option<MeterChannel> {
    if entry.get(flow).is_none() && entry.get(total).is_none() {
        return None;
    }
    let number = |key: &str| {
        entry[key]
            .as_f64()
            .or_else(|| entry[key].as_str()?.parse().ok())
            .filter(|value: &f64| value.is_finite())
    };
    Some(MeterChannel {
        id: entry["uuid"].as_str()?.to_owned(),
        name,
        flow: number(flow),
        total: number(total),
        import_tariff: match entry["type"].as_str() {
            Some("HAE_METER_v3_4") => Some(0),
            Some("HAE_METER_v3_6") => Some(1),
            _ => None,
        },
    })
}

pub type MeterSources = std::collections::HashMap<crate::plugins::Metric, String>;
pub struct MeterReading {
    pub metric: crate::plugins::Metric,
    pub flow: Option<f64>,
    pub total: Option<f64>,
    pub combined_import: bool,
}

pub type MeterFlows = Vec<MeterReading>;

fn import_reading(
    channels: &[MeterChannel],
    selected: &MeterChannel,
) -> Option<(Option<f64>, Option<f64>)> {
    let tariff = selected.import_tariff?;
    let other = channels
        .iter()
        .find(|channel| channel.import_tariff == Some(1 - tariff))?;
    let sum = |a: Option<f64>, b: Option<f64>| {
        a.zip(b)
            .map(|(a, b)| a + b)
            .filter(|sum| sum.is_finite() && *sum >= 0.0)
    };
    // An inactive P1 tariff can omit its instantaneous flow. Counter totals
    // still require both tariffs so the archive keeps a consistent baseline.
    let flow = match (selected.flow, other.flow) {
        (Some(a), Some(b)) => Some(a + b).filter(|value| value.is_finite()),
        (a, b) => a.or(b).filter(|value| value.is_finite()),
    };
    Some((flow, sum(selected.total, other.total)))
}

pub fn meter_flows(sources: &MeterSources) -> Result<MeterFlows, String> {
    use crate::plugins::Metric;
    let inventory = zwave_nodes()?;
    Ok(sources
        .iter()
        .filter_map(|(&metric, id)| {
            let kind = match metric {
                Metric::Electricity => "Electricity",
                Metric::Gas => "Gas",
                _ => return None,
            };
            let selected = inventory
                .iter()
                .filter(|node| node.connected == Some(true))
                .find_map(|node| {
                    node.channels
                        .iter()
                        .find(|channel| channel.id == *id && channel.name == kind)
                        .map(|channel| (node, channel))
                });
            let mut reading = MeterReading {
                metric,
                flow: None,
                total: None,
                combined_import: false,
            };
            if let Some((node, channel)) = selected {
                if node.kind == "HAE_METER_v3" {
                    if let Some((flow, total)) = import_reading(&node.channels, channel) {
                        reading.flow = flow;
                        reading.total = total;
                        reading.combined_import = true;
                        return Some(reading);
                    }
                }
                reading.flow = channel.flow;
                reading.total = channel.total;
            }
            Some(reading)
        })
        .collect())
}

pub struct Devices {
    pub nodes: Vec<Node>,
    pub p1_sources: Option<usize>,
    pub zwave_available: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PairMode {
    Include,
    Exclude,
}

pub enum PairStep {
    Finished(&'static str),
    Keys(Vec<String>, bool),
    Pin { digits: usize, dsk: String },
    ControllerPin(String),
}

pub enum PairRequest {
    Start,
    Stop,
    Grant { keys: Vec<String>, csa: bool },
    Pin(String),
    ConfirmController,
}

#[derive(Clone, Copy)]
pub enum BoilerChange {
    Protocol(bool),
    HotWater(HotWater),
}

pub enum Job {
    Refresh,
    Boiler(BoilerChange),
    Pair(PairMode, PairRequest),
    Rename(Node, String),
    Switch(Node, bool),
}

enum Reply {
    Snapshot(Result<Boiler, String>, Result<Devices, String>),
    Boiler(Result<Boiler, String>),
    Pair(Result<PairStep, String>),
    Device(Result<(), String>, Result<Devices, String>),
}

pub struct State {
    pub boiler: Option<Result<Boiler, String>>,
    pub devices: Option<Result<Devices, String>>,
    pub pairing: Option<PairMode>,
    pub step: Option<PairStep>,
    pub busy: bool,
    pub message: Option<String>,
    generation: u64,
    sender: std::sync::mpsc::Sender<(u64, Reply)>,
    receiver: std::sync::mpsc::Receiver<(u64, Reply)>,
}

impl State {
    pub fn new() -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            boiler: None,
            devices: None,
            pairing: None,
            step: None,
            busy: false,
            message: None,
            generation: 0,
            sender,
            receiver,
        }
    }

    pub fn submit(&mut self, job: Job) {
        let stop = matches!(job, Job::Pair(_, PairRequest::Stop));
        if (self.busy && !stop) || (self.pairing.is_some() && !matches!(job, Job::Pair(_, _))) {
            return;
        }
        if let Job::Pair(mode, _) = &job {
            self.pairing = Some(*mode);
            self.step = None;
        }
        self.busy = true;
        self.message = None;
        self.generation += 1;
        let generation = self.generation;
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let response = match job {
                Job::Refresh => Reply::Snapshot(boiler(), devices()),
                Job::Boiler(change) => Reply::Boiler(configure(change)),
                Job::Pair(mode, request) => Reply::Pair(pair(mode, request)),
                Job::Rename(node, name) => Reply::Device(rename(node, name), devices()),
                Job::Switch(node, on) => Reply::Device(switch(node, on), devices()),
            };
            let _ = sender.send((generation, response));
        });
    }

    pub fn update(&mut self) -> bool {
        let mut redraw = false;
        while let Ok((generation, response)) = self.receiver.try_recv() {
            if generation != self.generation {
                continue;
            }
            self.busy = false;
            redraw = true;
            match response {
                Reply::Snapshot(boiler, devices) => {
                    self.boiler = Some(boiler);
                    self.devices = Some(devices);
                }
                Reply::Boiler(Ok(boiler)) => {
                    self.boiler = Some(Ok(boiler));
                    self.message = Some("Boiler settings saved".into());
                }
                Reply::Boiler(Err(error)) => self.message = Some(error),
                Reply::Pair(Ok(PairStep::Finished(message))) => {
                    self.pairing = None;
                    self.submit(Job::Refresh);
                    self.message = Some(message.into());
                }
                Reply::Pair(Ok(step)) => self.step = Some(step),
                Reply::Pair(Err(error)) => {
                    self.pairing = None;
                    self.message = Some(error);
                }
                Reply::Device(result, inventory) => {
                    self.devices = Some(inventory);
                    self.message = Some(
                        result
                            .err()
                            .unwrap_or_else(|| "Device command accepted".into()),
                    );
                }
            }
        }
        redraw
    }
}

pub fn boiler() -> Result<Boiler, String> {
    let status = thermostat::status()?;
    let replies =
        boxtalk::thermostat(&["GetBoilerType", "GetDhwSettings"]).map_err(|err| err.to_string())?;
    let open_therm = boxtalk::field(&replies[0], "ot")
        .and_then(thermostat::open_therm_mode)
        .ok_or("Boiler mode unavailable")?;
    let hot_water = (|| {
        let read = |name| boxtalk::field(&replies[1], name)?.parse::<i32>().ok();
        let min = read("dhwMinSetpoint")?;
        let max = read("dhwMaxSetpoint")?;
        let target = read("dhwSetpoint")?;
        let enabled = read("dhwEnabled")? == 1;
        (min > 0 && max <= 100 && (min..=max).contains(&target)).then_some(HotWater {
            enabled,
            target,
            min,
            max,
        })
    })();
    Ok(Boiler {
        open_therm,
        connected: open_therm
            && status.ot_comm_error == "0"
            && matches!(status.burner_info.as_str(), "0" | "1" | "2" | "3"),
        hot_water,
    })
}

pub fn configure(change: BoilerChange) -> Result<Boiler, String> {
    let before = boiler()?;
    let (verb, args) = match change {
        BoilerChange::Protocol(mode) if mode == before.open_therm => return Ok(before),
        BoilerChange::Protocol(mode) => ("SetBoilerType", format!("<ot>{}</ot>", u8::from(!mode))),
        BoilerChange::HotWater(request) => {
            let limits = before
                .hot_water
                .filter(|_| before.connected && before.open_therm)
                .ok_or("Hot-water settings require a connected OpenTherm boiler.")?;
            if !(limits.min..=limits.max).contains(&request.target) {
                return Err("Hot-water temperature is outside the firmware limits.".into());
            }
            (
                "SetDhwSettings",
                format!(
                    "<dhwEnabled>{}</dhwEnabled><dhwSetpoint>{}</dhwSetpoint>",
                    u8::from(request.enabled),
                    request.target
                ),
            )
        }
    };
    let replies = boxtalk::thermostat_actions(&[(verb, &args)]).map_err(|err| err.to_string())?;
    if boxtalk::field(&replies[0], "Error").is_some()
        || boxtalk::field(&replies[0], "result") == Some("error")
    {
        return Err("Firmware rejected the boiler setting.".into());
    }
    let after = boiler()?;
    let matched = match change {
        BoilerChange::Protocol(mode) => mode == after.open_therm,
        BoilerChange::HotWater(request) => after.hot_water.is_some_and(|actual| {
            actual.enabled == request.enabled && actual.target == request.target
        }),
    };
    if matched {
        Ok(after)
    } else {
        Err("The firmware did not confirm the change.".into())
    }
}

fn zwave(query: &str, seconds: u64) -> Result<Value, String> {
    let body = thermostat::firmware_get_timeout("hdrv_zwave", query, Duration::from_secs(seconds))?;
    let value = zwave_response(&body)?;
    if value["result"] == "error"
        || value["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty())
    {
        return Err(value["error"]
            .as_str()
            .unwrap_or("Z-Wave operation failed")
            .to_owned());
    }
    Ok(value)
}

fn zwave_response(body: &str) -> Result<Value, String> {
    let mut messages = serde_json::Deserializer::from_str(body).into_iter::<Value>();
    let mut latest = messages
        .next()
        .ok_or("Empty Z-Wave response")?
        .map_err(|_| "Invalid Z-Wave response")?;
    for message in messages {
        latest = message.map_err(|_| "Invalid Z-Wave response")?;
    }
    Ok(latest)
}

pub fn devices() -> Result<Devices, String> {
    let nodes = zwave_nodes();
    let p1_sources = p1_sources().ok().map(|sources| sources.len());
    if p1_sources.is_none() && nodes.is_err() {
        return Err("Meter and Z-Wave inventories are unavailable".into());
    }
    Ok(Devices {
        zwave_available: nodes.is_ok(),
        nodes: nodes.unwrap_or_default(),
        p1_sources,
    })
}

fn p1_sources() -> Result<Vec<String>, String> {
    let body = thermostat::firmware_get("hcb_config", "action=getDeviceList.json")?;
    let inventory: Value = serde_json::from_str(&body).map_err(|_| "Invalid meter inventory")?;
    let devices = inventory["device"]
        .as_object()
        .ok_or("Missing device inventory")?;
    Ok(devices
        .iter()
        .filter(|(_, entry)| entry["package"] == "hdrv_p1" && entry["type"] == "connection_device")
        .map(|(id, entry)| entry["uuid"].as_str().unwrap_or(id).to_owned())
        .collect())
}

pub fn probe_meter_configuration() -> Result<(), String> {
    let sources = p1_sources()?;
    println!("{} configured meter sources", sources.len());
    for (index, source) in sources.iter().enumerate() {
        if source.is_empty()
            || source.len() > 128
            || !source
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b":-_.{}".contains(&c))
        {
            return Err("Invalid meter source identifier".into());
        }
        let device = format!("<deviceUuid>{source}</deviceUuid>");
        let meter = format!("<devUuid>{source}</devUuid>");
        for (verb, input) in [
            ("GetMeasureCapabilities", device.as_str()),
            ("GetSensorConfiguration", device.as_str()),
            ("GetAvailableSensorsForConfiguration", device.as_str()),
            ("GetMeterConfiguration", meter.as_str()),
        ] {
            match crate::boxtalk::invoke("hdrv_p1", "default", &[(verb, input)]) {
                Ok(replies) => {
                    let reply = &replies[0];
                    let flags: Vec<_> = [
                        "analogElec",
                        "p1Elec",
                        "laserElec",
                        "analogGas",
                        "p1Gas",
                        "analogWater",
                        "analogSolar",
                        "analogHeat",
                    ]
                    .into_iter()
                    .filter(|name| reply.contains(name))
                    .collect();
                    println!(
                        "Source {} {verb} returned a response. Sensor types: {}",
                        index + 1,
                        flags.join(", ")
                    );
                }
                Err(error) => println!("Source {} {verb}: {error}", index + 1),
            }
        }
    }
    Ok(())
}

fn zwave_nodes() -> Result<Vec<Node>, String> {
    let inventory = zwave("action=getDevices.json", 3)?;
    let entries = inventory.as_object().ok_or("Invalid Z-Wave inventory")?;
    let mut nodes = Vec::new();
    for (key, entry) in entries {
        if !key.starts_with("dev_") || key.contains('.') {
            continue;
        }
        let kind = entry["type"].as_str().unwrap_or("Z-Wave");
        let name = entry["DeviceName"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| entry["name"].as_str())
            .unwrap_or(kind);
        let classes = entry["supportedCC"].as_str().unwrap_or_default();
        let connected = match entry["IsConnected"].as_str() {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
        if let Some(uuid) = entry["uuid"].as_str() {
            let prefix = format!("{key}.");
            let channels = entries
                .iter()
                .filter(|(candidate, _)| *candidate == key || candidate.starts_with(&prefix))
                .flat_map(|(_, endpoint)| {
                    [
                        channel(
                            endpoint,
                            "Electricity",
                            "CurrentElectricityFlow",
                            "CurrentElectricityQuantity",
                        ),
                        channel(endpoint, "Gas", "CurrentGasFlow", "CurrentGasQuantity"),
                        channel(
                            endpoint,
                            "Water",
                            "CurrentWaterFlow",
                            "CurrentWaterQuantity",
                        ),
                    ]
                    .into_iter()
                    .flatten()
                })
                .collect();
            nodes.push(Node {
                id: uuid.into(),
                name: name.into(),
                kind: kind.into(),
                connected,
                meter: kind.contains("METER"),
                channels,
                switch: classes
                    .split_whitespace()
                    .any(|v| v.eq_ignore_ascii_case("25")),
            });
        }
    }
    Ok(nodes)
}

pub fn rename(node: Node, name: String) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        return Err("Enter a name between 1 and 64 bytes.".into());
    }
    zwave(
        &format!(
            "action=SetDeviceName&uuid={}&deviceName={}",
            download::query_value(&node.id),
            download::query_value(name)
        ),
        3,
    )?;
    if devices()?
        .nodes
        .iter()
        .any(|entry| entry.id == node.id && entry.name == name)
    {
        Ok(())
    } else {
        Err("The new name could not be confirmed.".into())
    }
}

pub fn switch(node: Node, enabled: bool) -> Result<(), String> {
    if !node.switch {
        return Err("This device does not support binary switching.".into());
    }
    zwave(
        &format!(
            "action=basicCommand&uuid={}&state={}",
            download::query_value(&node.id),
            if enabled { 255 } else { 0 }
        ),
        3,
    )?;
    Ok(())
}

pub fn pair(mode: PairMode, request: PairRequest) -> Result<PairStep, String> {
    let action = if mode == PairMode::Include {
        "IncludeDevice"
    } else {
        "ExcludeDevice"
    };
    let (query, timeout) = match request {
        PairRequest::Start if mode == PairMode::Include => ("event=add&lowPower=0".into(), 60),
        PairRequest::Start => ("event=delete".into(), 30),
        PairRequest::Stop => ("event=stop".into(), 3),
        PairRequest::Grant { keys, csa } => {
            if keys.is_empty()
                || keys.iter().any(|key| {
                    key.is_empty()
                        || !key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_ ".contains(&b))
                })
            {
                return Err("Unrecognized Z-Wave security key.".into());
            }
            let keys: String = keys.iter().map(|key| format!("<key>{key}</key>")).collect();
            (
                format!(
                    "event=keyGrant&accept=1&csa={}&keys={}",
                    u8::from(csa),
                    download::query_value(&keys)
                ),
                30,
            )
        }
        PairRequest::Pin(pin) if pin.len() <= 10 && pin.bytes().all(|b| b.is_ascii_digit()) => {
            (format!("event=ssaAuth&accept=1&dskUserInput={pin}"), 120)
        }
        PairRequest::Pin(_) => return Err("Invalid Z-Wave PIN.".into()),
        PairRequest::ConfirmController => ("event=csaAuth".into(), 120),
    };
    let stop = query == "event=stop";
    let response = zwave(
        &format!("action={action}&timeout={timeout}&{query}"),
        timeout + 4,
    )?;
    let step = response["status"].as_str().unwrap_or_default();
    Ok(match step {
        "added" => PairStep::Finished("Device added"),
        "deleted" => PairStep::Finished("Device removed"),
        "canceled" | "stopped" => PairStep::Finished("Setup cancelled"),
        "keyGrant" => PairStep::Keys(
            response["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .take(6)
                .collect(),
            response["csa"].as_str() == Some("1"),
        ),
        "ssaAuth" => {
            let digits = response["userInputDigits"]
                .as_u64()
                .or_else(|| response["userInputDigits"].as_str()?.parse().ok())
                .ok_or("Invalid Z-Wave PIN request")?;
            if digits > 10 {
                return Err("Invalid Z-Wave PIN request".into());
            }
            PairStep::Pin {
                digits: digits as usize,
                dsk: response["dsk"].as_str().unwrap_or_default().into(),
            }
        }
        "csaAuth" => PairStep::ControllerPin(response["dsk"].as_str().unwrap_or_default().into()),
        _ if stop => PairStep::Finished("Setup cancelled"),
        "not_primary" => return Err("The controller is not primary.".into()),
        "timeout" => return Err("Z-Wave setup timed out.".into()),
        _ => return Err("Z-Wave setup was not confirmed.".into()),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn p1_import_follows_both_tariffs_and_excludes_export() {
        let channels: Vec<_> = [("4", 506.0, 1000.0), ("5", 60.0, 400.0), ("6", 0.0, 2000.0)]
            .into_iter()
            .map(|(endpoint, flow, total)| {
                super::channel(
                    &serde_json::json!({
                        "uuid": endpoint, "type": format!("HAE_METER_v3_{endpoint}"),
                        "flow": flow, "total": total,
                    }),
                    "Electricity",
                    "flow",
                    "total",
                )
                .unwrap()
            })
            .collect();
        assert_eq!(
            super::import_reading(&channels, &channels[0]),
            Some((Some(506.0), Some(3000.0)))
        );
        assert_eq!(
            super::import_reading(&channels, &channels[2]),
            Some((Some(506.0), Some(3000.0)))
        );
        assert_eq!(super::import_reading(&channels, &channels[1]), None);
        let mut channels = channels;
        channels[2].flow = None;
        assert_eq!(
            super::import_reading(&channels, &channels[2]),
            Some((Some(506.0), Some(3000.0)))
        );
        channels[0].flow = Some(-250.0);
        assert_eq!(
            super::import_reading(&channels, &channels[0]),
            Some((Some(-250.0), Some(3000.0)))
        );
        channels[2].flow = Some(0.0);
        assert_eq!(
            super::import_reading(&channels, &channels[2]),
            Some((Some(-250.0), Some(3000.0)))
        );
        channels[0].flow = Some(506.0);
        channels[2].flow = None;
        channels[2].total = None;
        assert_eq!(
            super::import_reading(&channels, &channels[0]),
            Some((Some(506.0), None))
        );
    }

    #[test]
    fn reads_the_final_status_in_the_firmware_stop_response() {
        let response =
            super::zwave_response(r#"{"status":"canceled"}{"status":"stopped"}"#).unwrap();
        assert_eq!(response["status"], "stopped");
        assert!(super::zwave_response(r#"{"status":"canceled"}garbage"#).is_err());
    }
}
