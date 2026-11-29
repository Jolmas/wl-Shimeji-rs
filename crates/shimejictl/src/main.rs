mod client;
mod convert;

use anyhow::{anyhow, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use client::{Client, StartMode, StartOptions};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wl_ipc::Message;

#[derive(Debug, Parser)]
#[command(name = "shimejictl", about = "CLI client for the wl_shimeji overlay")]
struct Cli {
    /// Path to the shimeji-overlayd socket.
    /// `-s` se reserva para `--select` en los subcomandos, como en el CLI Python
    /// original y en shimeji-gui-rs; aquí se usa `-S` para no absorberlo.
    #[arg(short = 'S', long = "socket", global = true)]
    socket: Option<PathBuf>,
    /// Enable verbose logging
    #[arg(short = 'v', long = "verbose", global = true)]
    verbose: bool,
    /// Path to the shimeji-overlayd config
    #[arg(short = 'c', long = "config", global = true)]
    config: Option<PathBuf>,
    /// Path to the shimeji-overlayd config root directory
    #[arg(short = 'C', long = "config-root", visible_alias = "cr", global = true)]
    config_root: Option<PathBuf>,
    /// Do not start the overlay
    #[arg(long, global = true, conflicts_with = "do_start")]
    do_not_start: bool,
    /// Start the overlay
    #[arg(long, global = true)]
    do_start: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Mascot(MascotArgs),
    Environment(EnvironmentArgs),
    Prototypes(PrototypesArgs),
    Convert(ConvertArgs),
    Config(ConfigArgs),
    Stop,
    Foreground,
    Summon(SummonArgs),
    Dismiss(DismissArgs),
    SetBehavior(SetBehaviorArgs),
    RestoreWindows,
    Export(ExportArgs),
    Import(ImportArgs),
    List,
}

#[derive(Debug, Args)]
struct MascotArgs {
    #[command(subcommand)]
    action: MascotAction,
}

#[derive(Debug, Subcommand)]
enum MascotAction {
    Summon(SummonArgs),
    Dismiss(DismissArgs),
    SetBehavior(SetBehaviorArgs),
}

#[derive(Debug, Args)]
struct SummonArgs {
    name: String,
    /// Igual que el CLI Python: `-s` dentro de `summon` es `--select`.
    #[arg(short = 's', long)]
    select: bool,
    #[arg(short = 'e', long)]
    environment: Vec<String>,
    #[arg(short = 'x')]
    x: Option<String>,
    #[arg(short = 'y')]
    y: Option<String>,
    #[arg(long)]
    position: Option<String>,
    #[arg(short = 'b', long, default_value = "")]
    behavior: String,
}

#[derive(Debug, Args)]
struct DismissArgs {
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// Igual que el CLI Python: `-s` dentro de `dismiss` es `--select`.
    #[arg(short = 's', long)]
    select: bool,
    #[arg(short = 'e', long)]
    environment: Vec<String>,
    #[arg(short = 'a', long)]
    all: bool,
    #[arg(short = 'o', long)]
    filter_other: bool,
    #[arg(long = "filter-same-type", visible_alias = "fs")]
    filter_same_type: bool,
}

#[derive(Debug, Args)]
struct SetBehaviorArgs {
    #[arg(short = 'i', long)]
    id: Option<String>,
    #[arg(long)]
    select: bool,
    behavior_name: String,
}

#[derive(Debug, Args)]
struct EnvironmentArgs {
    #[command(subcommand)]
    action: EnvironmentAction,
}

#[derive(Debug, Subcommand)]
enum EnvironmentAction {
    List,
    Close {
        #[arg(short = 'i', long)]
        id: Option<String>,
        #[arg(long)]
        select: bool,
    },
    Info {
        #[arg(short = 'i', long)]
        id: Option<String>,
        #[arg(long)]
        select: bool,
    },
}

#[derive(Debug, Args)]
struct PrototypesArgs {
    #[command(subcommand)]
    action: PrototypesAction,
}

#[derive(Debug, Subcommand)]
enum PrototypesAction {
    List {
        #[arg(short = 'd', long)]
        detailed: bool,
    },
    Info {
        name: Vec<String>,
    },
    Reload {
        path: Vec<String>,
    },
    ReloadAll,
    Export(ExportArgs),
    Import(ImportArgs),
}

#[derive(Debug, Args)]
struct ExportArgs {
    #[arg(short = 'i', long)]
    name: Vec<String>,
    #[arg(short = 'o', long)]
    output: Vec<String>,
    #[arg(short = 'f', long)]
    force: bool,
}

#[derive(Debug, Args)]
struct ImportArgs {
    input: Vec<String>,
    #[arg(short = 'f', long)]
    force: bool,
}

#[derive(Debug, Args)]
struct ConvertArgs {
    input: PathBuf,
    #[arg(short = 'O', long, required = true)]
    output: PathBuf,
    #[arg(short = 'f', long)]
    force: bool,
}

#[derive(Debug, Args)]
struct ConfigArgs {
    #[command(subcommand)]
    subcommand: ConfigAction,
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    List,
    Get { key: String },
    Set { key: String, value: String },
}

fn main() {
    // Como las herramientas Unix: salir silenciosamente si el lector cierra
    // el pipe, en vez de imprimir un panic de Rust.
    unsafe {
        nix::libc::signal(nix::libc::SIGPIPE, nix::libc::SIG_DFL);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err)
            if matches!(
                err.kind(),
                clap::error::ErrorKind::MissingSubcommand
                    | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) =>
        {
            // Como el original, imprime la ayuda por stdout y sale con 1.
            // Se genera desde la propia definición de clap: no hay fixtures externos.
            Cli::command().print_help().expect("could not print help");
            std::process::exit(1);
        }
        Err(err) => err.exit(),
    };
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("ERROR:__main__:{err}");
            std::process::exit(1);
        }
    }
}

fn socket_path(cli: &Cli) -> PathBuf {
    cli.socket
        .clone()
        .unwrap_or_else(client::default_socket_path)
}

fn start_options(cli: &Cli) -> StartOptions {
    StartOptions {
        mode: if cli.do_not_start {
            StartMode::Never
        } else if cli.do_start {
            StartMode::Always
        } else {
            StartMode::Auto
        },
        socket: cli.socket.clone(),
        config: cli.config.clone(),
        config_root: cli.config_root.clone(),
        verbose: cli.verbose,
    }
}

fn run(cli: Cli) -> Result<i32> {
    match &cli.command {
        Command::Config(args) => {
            let options = StartOptions {
                mode: StartMode::Never,
                socket: cli.socket.clone(),
                config: cli.config.clone(),
                config_root: cli.config_root.clone(),
                verbose: cli.verbose,
            };
            match Client::connect(&socket_path(&cli), &options) {
                Ok(client) => config_remote(&client, args),
                Err(_) => config_local(&cli, args),
            }
        }
        Command::Convert(args) => convert::run(args),
        _ => {
            let options = start_options(&cli);
            let client = Client::connect(&socket_path(&cli), &options)?;
            dispatch(&cli, &client)
        }
    }
}

/// Configuración local cuando el daemon no está corriendo.
fn config_local(cli: &Cli, args: &ConfigArgs) -> Result<i32> {
    let path = cli
        .config
        .clone()
        .unwrap_or_else(client::default_config_path);
    if !path.exists() {
        println!(
            "Config file not found at {}! Please start wl_shimeji at least once before editing it.",
            path.display()
        );
        return Ok(1);
    }
    // El handler local del original lee sólo las claves presentes en el archivo,
    // en su orden, y las reescribe con sus nombres públicos al hacer `set`.
    let text = std::fs::read_to_string(&path)?;
    let mut values: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let Some(def) = wl_config::key_by_internal(raw_key) else {
            continue;
        };
        if let Some(existing) = values.iter_mut().find(|(k, _)| k == def.public) {
            existing.1 = raw_value.trim().to_string();
        } else {
            values.push((def.public.to_string(), raw_value.trim().to_string()));
        }
    }
    match &args.subcommand {
        ConfigAction::List => {
            println!("Config:");
            for (key, value) in &values {
                println!("{key}: {value}");
            }
            Ok(0)
        }
        ConfigAction::Get { key } => {
            if wl_config::key_by_public(key).is_none() {
                println!("Unknown key: {key}\nAvailable keys:");
                for k in wl_config::KEYS {
                    println!("  - {}", k.public);
                }
                return Ok(1);
            }
            let value = values
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.as_str())
                .unwrap_or("Key not found");
            println!("{value}");
            Ok(0)
        }
        ConfigAction::Set { key, value } => {
            let Some(def) = wl_config::key_by_public(key) else {
                println!("Unknown key: {key}\nAvailable keys:");
                for k in wl_config::KEYS {
                    println!("  - {}", k.public);
                }
                return Ok(1);
            };
            if let Some(existing) = values.iter_mut().find(|(k, _)| k == def.public) {
                existing.1 = value.clone();
            } else {
                values.push((def.public.to_string(), value.clone()));
            }
            let mut out = String::new();
            for (public, value) in &values {
                let internal = wl_config::key_by_public(public)
                    .map(|k| k.internal)
                    .unwrap_or(public);
                out.push_str(&format!("{internal}={value}\n"));
            }
            std::fs::write(&path, out)?;
            Ok(0)
        }
    }
}

fn config_remote(client: &Client, args: &ConfigArgs) -> Result<i32> {
    match &args.subcommand {
        ConfigAction::List => {
            println!("Config:");
            client.send(Message::ListConfigKeys, &[])?;
            let packets = client.dispatch_until(
                std::time::Duration::from_secs(5),
                |p| matches!(Message::from_packet(p), Ok(Message::ConfigKey { key, .. }) if key.is_empty()),
            )?;
            for packet in packets {
                match Message::from_packet(&packet)? {
                    Message::ConfigKey { key, value } if !key.is_empty() => {
                        let display = wl_config::key_by_public(&key)
                            .map(|k| k.display)
                            .unwrap_or(&key);
                        println!("  - {display} ({key}) = {value}");
                    }
                    Message::Notice { .. } => client::print_notice(&Message::from_packet(&packet)?),
                    _ => {}
                }
            }
            Ok(0)
        }
        ConfigAction::Get { key } => {
            client.send(Message::GetConfigKey { key: key.clone() }, &[])?;
            let packets = client.dispatch_until(std::time::Duration::from_secs(5), |p| {
                matches!(
                    Message::from_packet(p),
                    Ok(Message::ConfigKey { .. }) | Ok(Message::Notice { .. })
                )
            })?;
            for packet in packets {
                match Message::from_packet(&packet)? {
                    Message::ConfigKey { key: k, value } => {
                        let display = wl_config::key_by_public(&k)
                            .map(|v| v.display)
                            .unwrap_or(&k);
                        println!("  - {display} ({k}) = {value}");
                    }
                    msg @ Message::Notice { .. } => {
                        client::print_notice(&msg);
                        return Ok(1);
                    }
                    _ => {}
                }
            }
            Ok(0)
        }
        ConfigAction::Set { key, value } => {
            client.send(
                Message::SetConfigKey {
                    key: key.clone(),
                    value: value.clone(),
                },
                &[],
            )?;
            let packets = client.dispatch_until(std::time::Duration::from_secs(5), |p| {
                matches!(
                    Message::from_packet(p),
                    Ok(Message::ConfigKey { .. }) | Ok(Message::Notice { .. })
                )
            })?;
            for packet in packets {
                match Message::from_packet(&packet)? {
                    Message::ConfigKey { key: k, value } => {
                        let display = wl_config::key_by_public(&k)
                            .map(|v| v.display)
                            .unwrap_or(&k);
                        println!("  - {display} ({k}) = {value}");
                    }
                    msg @ Message::Notice { .. } => {
                        client::print_notice(&msg);
                        return Ok(1);
                    }
                    _ => {}
                }
            }
            Ok(0)
        }
    }
}

/// Genera un `object_id` con la etiqueta de tipo del original.
fn ephemeral_id(kind: wl_ipc::ObjectType) -> u32 {
    let random = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_nanos() as u32))
        .unwrap_or(1)
        & 0x00ff_ffff;
    wl_ipc::tagged(random.max(1), kind)
}

/// Filtra las salidas por nombre, id etiquetado o id plano (`-e`).
fn matching_environments<'a>(
    environments: &'a [wl_ipc::EnvironmentAnnouncement],
    wanted: &[String],
) -> Vec<&'a wl_ipc::EnvironmentAnnouncement> {
    if wanted.is_empty() {
        return environments.iter().collect();
    }
    environments
        .iter()
        .filter(|env| {
            wanted.iter().any(|value| {
                value == &env.name
                    || value.parse::<u32>() == Ok(env.id)
                    || value.parse::<u32>() == Ok(wl_ipc::untagged(env.id))
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct SelectionPick {
    environment_id: u32,
    mascot_id: u32,
    x: i32,
    y: i32,
}

enum SelectionOutcome {
    Done(SelectionPick),
    Cancelled,
    Failed,
}

/// Pide al daemon una posición (y opcionalmente una mascota) interactiva.
///
/// Se usa un bucle propio con `try_recv`: `dispatch_until` es bloqueante y no
/// respeta el timeout si no llega ningún paquete. El id de selección viaja
/// etiquetado en el payload y en la cabecera de la cancelación.
fn select_position(
    client: &Client,
    environment_filter: &[String],
    prompt: &str,
) -> Result<SelectionOutcome> {
    let environments = matching_environments(&client.session.environments, environment_filter);
    if environments.is_empty() {
        return Err(anyhow!("No environments available"));
    }
    let id = ephemeral_id(wl_ipc::ObjectType::Selection);
    client.send(
        Message::Select {
            new_id: id,
            environments: environments.iter().map(|e| e.id).collect(),
        },
        &[],
    )?;
    println!("{prompt}");

    // El original espera indefinidamente; aquí un límite evita colgar la CLI
    // si el compositor no entrega el clic (por ejemplo, sin layer shell).
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if Instant::now() >= deadline {
            client.send_with_object(Message::SelectionCancel, id, &[])?;
            eprintln!("ERROR:__main__:Selection timed out");
            return Ok(SelectionOutcome::Failed);
        }
        let Some(packet) = client.try_recv()? else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        // El daemon Rust envía `SelectionCanceled` con object_id 0, así que
        // se empareja por opcode y se comprueba el id sólo si viene presente.
        if packet.object_id != 0 && packet.object_id != id {
            continue;
        }
        match Message::from_packet(&packet) {
            Ok(Message::SelectionDone {
                environment_id,
                mascot_id,
                x,
                y,
                ..
            }) => {
                return Ok(SelectionOutcome::Done(SelectionPick {
                    environment_id,
                    mascot_id,
                    x: x as i32,
                    y: y as i32,
                }));
            }
            Ok(Message::SelectionCanceled) => {
                println!("Selection cancelled");
                return Ok(SelectionOutcome::Cancelled);
            }
            Ok(message @ Message::Notice { severity: 2, .. }) => {
                client::print_notice(&message);
                return Ok(SelectionOutcome::Failed);
            }
            Ok(message) => client::print_notice(&message),
            Err(err) => eprintln!("WARNING:__main__:Ignoring malformed IPC packet: {err}"),
        }
    }
}

fn export_prototypes(client: &Client, args: &ExportArgs) -> Result<i32> {
    use std::os::fd::{FromRawFd, IntoRawFd};

    if args.name.is_empty() {
        eprintln!("WARNING: No prototypes selected");
        return Ok(0);
    }
    let output_dir = args.output.len() == 1 && std::path::Path::new(&args.output[0]).is_dir();
    let mut files = Vec::new();
    for (index, name) in args.name.iter().enumerate() {
        let target = if output_dir {
            std::path::Path::new(&args.output[0]).join(format!("{name}.wlshm"))
        } else {
            std::path::PathBuf::from(
                args.output
                    .get(index)
                    .ok_or_else(|| anyhow!("Not enough output paths"))?,
            )
        };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        if args.force {
            options.truncate(true);
        } else {
            options.create_new(true);
        }
        match options.open(&target) {
            Ok(file) => files.push(file.into_raw_fd()),
            Err(err) => {
                eprintln!(
                    "ERROR: Failed to open file '{}' for writing: {err}",
                    target.display()
                );
                for fd in files {
                    let _ = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
                }
                return Ok(1);
            }
        }
    }

    let mut pending = std::collections::HashMap::new();
    for (name, fd) in args.name.iter().zip(files.iter()) {
        let Some(prototype) = find_protocol(&client.session.protocols, name) else {
            eprintln!("ERROR: Prototype '{name}' not found");
            let _ = unsafe { std::os::fd::OwnedFd::from_raw_fd(*fd) };
            continue;
        };
        let id = ephemeral_id(wl_ipc::ObjectType::Export);
        client.send_with_object(
            Message::ExportPrototype {
                new_id: id,
                prototype_id: prototype.id,
            },
            id,
            &[*fd],
        )?;
        pending.insert(id, prototype.name.clone());
    }
    if pending.is_empty() {
        return Ok(1);
    }
    client.dispatch_until(std::time::Duration::from_secs(10), |packet| {
        if let Ok(message) = Message::from_packet(packet) {
            match message {
                Message::ExportFinished => {
                    if let Some(name) = pending.remove(&packet.object_id) {
                        eprintln!("INFO:__main__:Successfully exported prototype '{name}'");
                    }
                }
                Message::ExportFailed { code } => {
                    if let Some(name) = pending.remove(&packet.object_id) {
                        eprintln!("ERROR:__main__:Failed to export prototype '{name}': {code}");
                    }
                }
                _ => {}
            }
        }
        pending.is_empty()
    })?;
    Ok(0)
}

fn import_prototypes(client: &Client, args: &ImportArgs) -> Result<i32> {
    use std::os::fd::IntoRawFd;

    let mut pending = std::collections::HashSet::new();
    for path in &args.input {
        if !std::path::Path::new(path).exists() {
            eprintln!("ERROR:__main__:File '{path}' does not exist");
            return Ok(1);
        }
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(_err) => {
                eprintln!("ERROR: Failed to open file '{path}' for reading: {_err}");
                continue;
            }
        };
        let mut header = [0u8; 4];
        use std::io::{Read, Seek, SeekFrom};
        let is_wlshm = file.read_exact(&mut header).is_ok() && header == *b"WLPK";
        file.seek(SeekFrom::Start(0))?;
        if !is_wlshm {
            eprintln!(
                "WARNING:__main__:File '{path}' is not a valid wl_shimeji prototype, please first convert it to a wl_shimeji prototype using shimeji-convert command"
            );
            continue;
        }
        let fd = file.into_raw_fd();
        let id = ephemeral_id(wl_ipc::ObjectType::Import);
        client.send_flagged(
            Message::ImportPrototype { new_id: id },
            id,
            if args.force { 1 } else { 0 },
            &[fd],
        )?;
        pending.insert(id);
    }
    if pending.is_empty() {
        return Ok(1);
    }
    client.dispatch_until(std::time::Duration::from_secs(30), |packet| {
        if let Ok(message) = Message::from_packet(packet) {
            match message {
                Message::ImportFinished { path } => {
                    eprintln!(
                        "INFO:__main__:Successfully imported prototype referenced by id {}",
                        packet.object_id
                    );
                    let _ = client.send(Message::ReloadPrototype { path }, &[]);
                    pending.remove(&packet.object_id);
                }
                Message::ImportFailed { code } => {
                    let errors = [
                        "Unknown error",
                        "Invalid file format",
                        "Invalid mascot version",
                        "Referenced prototype already exists. Use -f to overwrite",
                        "File referenced by fd is not valid TAR file",
                        "Invalid mascot version",
                        "FD points not to a file",
                        "FD opened in invalid mode",
                    ];
                    eprintln!(
                        "ERROR:__main__:Failed to import prototype referenced by id {}: {}",
                        packet.object_id,
                        errors
                            .get(code as usize)
                            .copied()
                            .unwrap_or("Unknown error")
                    );
                    pending.remove(&packet.object_id);
                }
                _ => {}
            }
        }
        pending.is_empty()
    })?;
    Ok(0)
}

fn dispatch(cli: &Cli, client: &Client) -> Result<i32> {
    match &cli.command {
        Command::Mascot(args) => match &args.action {
            MascotAction::Summon(args) => summon(client, args),
            MascotAction::Dismiss(args) => dismiss(client, args),
            MascotAction::SetBehavior(args) => set_behavior(client, args),
        },
        Command::Summon(args) => summon(client, args),
        Command::Dismiss(args) => dismiss(client, args),
        Command::SetBehavior(args) => set_behavior(client, args),
        Command::Environment(args) => match &args.action {
            EnvironmentAction::List => {
                for env in &client.session.environments {
                    let mascots = client
                        .session
                        .mascots
                        .iter()
                        .filter(|(e, _, _)| *e == env.id)
                        .count();
                    println!(
                        "Environment(id={}, name={}, description={}, pos=({},{}), size=({},{}), scale={:?}, with {} mascots)",
                        env.id, env.name, env.description, env.x, env.y, env.width, env.height,
                        env.scale, mascots
                    );
                }
                Ok(0)
            }
            EnvironmentAction::Info { id, select } => {
                // El CLI original guarda los IDs como enteros en el diccionario,
                // pero argparse entrega `-i` como str: nunca encuentra el ID.
                if !*select && id.is_some() {
                    println!("Invalid environment id!");
                    return Ok(1);
                }
                let pick = match select_position(client, &[], "Select screen to get info about.")? {
                    SelectionOutcome::Done(pick) => pick,
                    SelectionOutcome::Cancelled => return Ok(0),
                    SelectionOutcome::Failed => return Ok(1),
                };
                let Some(env) = client
                    .session
                    .environments
                    .iter()
                    .find(|e| e.id == pick.environment_id)
                else {
                    println!("Invalid environment id!");
                    return Ok(1);
                };
                let mascots = client
                    .session
                    .mascots
                    .iter()
                    .filter(|(e, _, _)| *e == env.id)
                    .count();
                println!(
                    "Environment(id={}, name={}, description={}, pos=({},{}), size=({},{}), scale={:?}, with {} mascots)",
                    env.id, env.name, env.description, env.x, env.y, env.width, env.height,
                    env.scale, mascots
                );
                Ok(0)
            }
            EnvironmentAction::Close { id, select } => {
                if !*select && id.is_some() {
                    println!("Invalid environment!");
                    return Ok(1);
                }
                let pick = match select_position(
                    client,
                    &[],
                    "Select screen to close. (Closes overlay on that screen)",
                )? {
                    SelectionOutcome::Done(pick) => pick,
                    SelectionOutcome::Cancelled => return Ok(0),
                    SelectionOutcome::Failed => return Ok(1),
                };
                let Some(env) = client
                    .session
                    .environments
                    .iter()
                    .find(|e| e.id == pick.environment_id)
                else {
                    println!("Invalid environment!");
                    return Ok(1);
                };
                client.send_with_object(Message::EnvironmentClose, env.id, &[])?;
                println!("Closing environment {}", env.id);
                Ok(0)
            }
        },
        Command::Prototypes(args) => match &args.action {
            PrototypesAction::List { detailed } => {
                println!("Available prototypes:");
                for proto in &client.session.protocols {
                    if *detailed {
                        print_prototype_details(proto);
                    } else {
                        println!("{}: {}", proto.id & 0x00ff_ffff, proto.display_name);
                    }
                }
                Ok(0)
            }
            PrototypesAction::Info { name } => {
                for n in name {
                    if let Some(p) = find_protocol(&client.session.protocols, n) {
                        print_prototype_details(p);
                    } else {
                        eprintln!("ERROR:__main__:Prototype '{n}' not found");
                    }
                }
                Ok(0)
            }
            PrototypesAction::Reload { path } => {
                for p in path {
                    client.send(Message::ReloadPrototype { path: p.clone() }, &[])?;
                }
                Ok(0)
            }
            PrototypesAction::ReloadAll => {
                client.send(
                    Message::ReloadPrototype {
                        path: String::new(),
                    },
                    &[],
                )?;
                Ok(0)
            }
            PrototypesAction::Export(args) => export_prototypes(client, args),
            PrototypesAction::Import(args) => import_prototypes(client, args),
        },
        Command::Export(args) => export_prototypes(client, args),
        Command::Import(args) => import_prototypes(client, args),
        Command::Stop => {
            client.send(Message::Stop, &[])?;
            Ok(0)
        }
        Command::Foreground => {
            std::thread::park();
            Ok(0)
        }
        Command::List => {
            println!("Available prototypes:");
            for proto in &client.session.protocols {
                println!("{}: {}", proto.id & 0x00ff_ffff, proto.display_name);
            }
            Ok(0)
        }
        Command::RestoreWindows => {
            client.send(Message::PluginRestoreWindows, &[])?;
            Ok(0)
        }
        Command::Config(_) | Command::Convert(_) => unreachable!("handled before dispatch"),
    }
}

fn find_protocol<'a>(
    protocols: &'a [client::Protocol],
    name: &str,
) -> Option<&'a client::Protocol> {
    if let Ok(id) = name.parse::<u32>() {
        return protocols.iter().find(|p| p.id & 0x00ff_ffff == id);
    }
    // `lv_variant` del original compara nombres y nombres visibles, en ese orden.
    let mut best: Option<(String, usize)> = None;
    for proto in protocols {
        for candidate in [&proto.name, &proto.display_name] {
            let distance = levenshtein(&candidate.to_lowercase(), &name.to_lowercase());
            if best.as_ref().map(|(_, d)| distance < *d).unwrap_or(true) {
                best = Some((candidate.clone(), distance));
            }
        }
    }
    let best = best?.0;
    protocols
        .iter()
        .find(|p| p.name == best || p.display_name == best)
}

fn terminal_columns() -> usize {
    unsafe {
        let mut size = std::mem::MaybeUninit::<nix::libc::winsize>::uninit();
        if nix::libc::ioctl(1, nix::libc::TIOCGWINSZ, size.as_mut_ptr()) == 0 {
            return size.assume_init().ws_col as usize;
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(80)
}

/// `round()` de Python: empates al par más cercano, no away-from-zero.
fn py_round(value: f64) -> i64 {
    let floor = value.floor();
    let fraction = value - floor;
    if fraction < 0.5 {
        floor as i64
    } else if fraction > 0.5 {
        floor as i64 + 1
    } else {
        let base = floor as i64;
        if base % 2 == 0 {
            base
        } else {
            base + 1
        }
    }
}

fn print_prototype_details(proto: &client::Protocol) {
    let header = format!(
        "[Prototype \"{}\" (aka \"{}\")]",
        proto.display_name, proto.name
    );
    let quarter = terminal_columns() as f64 / 4.0;
    let left = py_round(quarter - header.len() as f64 / 2.0).max(0) as usize;
    println!("{}{}{}", "-".repeat(left), header, "-".repeat(left));
    println!("Id: {}", proto.id & 0x00ff_ffff);
    println!("Name: {}", proto.name);
    println!("Display name: {}", proto.display_name);
    println!("Author: ");
    println!("Version: 0");
    println!("Prototype store path: {}", proto.path);
    println!("Actions:");
    for action in &proto.actions {
        println!("  - {action}");
    }
    println!("Behaviors:");
    for (behavior, _) in &proto.behaviors {
        println!("  - {behavior}");
    }
    println!();
    println!("Object id: {}", proto.id);
    let header = "[END]";
    let left = py_round(quarter - header.len() as f64 / 2.0).max(0) as usize;
    println!("{}{}{}", "-".repeat(left), header, "-".repeat(left));
    println!();
}

fn levenshtein(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.chars().count()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.chars().enumerate() {
            let old = row[j + 1];
            row[j + 1] = (row[j + 1] + 1)
                .min(row[j] + 1)
                .min(prev + usize::from(ca != cb));
            prev = old;
        }
    }
    *row.last().unwrap_or(&0)
}

/// Equivalente a `64 + random.randint(0, width - 128)` del CLI Python.
fn random_summon_x(width: u32) -> i32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos ^ ((std::process::id() as u64) << 32) | 1;
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    if width < 128 {
        return (width / 2) as i32;
    }
    let span = (width - 128) as u64;
    64 + (state % (span + 1)) as i32
}

fn summon(client: &Client, args: &SummonArgs) -> Result<i32> {
    let Some(proto) = find_protocol(&client.session.protocols, &args.name) else {
        return Err(anyhow!("Prototype '{}' not found", args.name));
    };
    let (env, x, y) = if args.select {
        let name = if proto.display_name.is_empty() {
            &proto.name
        } else {
            &proto.display_name
        };
        let prompt = format!("Using {name} Select spot to spawn new mascot.");
        match select_position(client, &args.environment, &prompt)? {
            SelectionOutcome::Done(pick) => (pick.environment_id, pick.x, pick.y),
            SelectionOutcome::Cancelled => return Ok(0),
            SelectionOutcome::Failed => return Ok(1),
        }
    } else {
        // `-e` puede traer el nombre de la salida o su id (con o sin tag).
        let environment = matching_environments(&client.session.environments, &args.environment)
            .into_iter()
            .next();
        let Some(environment) = environment else {
            return Err(anyhow!("No environments available"));
        };
        let (x, y) = if let Some(position) = &args.position {
            position
                .split_once(',')
                .map(|(x, y)| (x.parse().unwrap_or(-1), y.parse().unwrap_or(128)))
                .unwrap_or((-1, 128))
        } else {
            // El CLI Python original interpreta `-1` como "elige al azar":
            // `xpos = 64 + random.randint(0, width - 128)`. Pasar el -1 literal
            // al daemon sitúa la mascota fuera de la pantalla (además del
            // desplazamiento del anchor del sprite).
            // Sólo el valor por omisión se aleatoriza; `-x -1` explícito se
            // respeta, como en el original (`"-1" != -1` en el CLI Python).
            let x = match args.x.as_deref() {
                None => random_summon_x(environment.width),
                Some(value) => value.parse().unwrap_or(-1),
            };
            (
                x,
                args.y
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(128),
            )
        };
        (environment.id, x, y)
    };
    client.send(
        Message::Spawn {
            prototype_id: proto.id,
            environment_id: env,
            x,
            y,
            behavior: args.behavior.clone(),
        },
        &[],
    )?;
    // El daemon avisa si no pudo crear la mascota; antes la CLI devolvía 0
    // aunque el spawn se hubiera descartado silenciosamente. Se sondea sin
    // bloquear para no quedarse colgada si no llega ningún paquete.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let mut failed = false;
    while std::time::Instant::now() < deadline {
        let Some(packet) = client.try_recv()? else {
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        };
        if let Ok(message) = Message::from_packet(&packet) {
            failed |= matches!(&message, Message::Notice { severity: 2, .. });
            client::print_notice(&message);
        }
        if failed {
            break;
        }
    }
    Ok(if failed { 1 } else { 0 })
}

/// Los IDs del handshake ya llevan la etiqueta de objeto; los escritos a mano
/// pueden venir sin ella.
fn mascot_object_id(id: u32) -> u32 {
    if id >> 24 == wl_ipc::ObjectType::Mascot as u32 {
        id
    } else {
        wl_ipc::tagged(id, wl_ipc::ObjectType::Mascot)
    }
}

/// Resuelve las mascotas que debe eliminar `dismiss`.
///
/// `--all`, `--filter-other` y `--filter-same-type` necesitan el listado completo
/// de mascotas, no sólo la seleccionada. Antes los filtros se aplicaban encima
/// de `ids` (que sólo contenía la selección), así que `Descartar los demás`
/// terminaba con una lista vacía y no eliminaba nada.
fn dismissal_targets(
    selected: &[u32],
    mascots: &[(u32, u32, u32)],
    environments: &[u32],
    all: bool,
    filter_other: bool,
    filter_same_type: bool,
) -> Vec<u32> {
    let selected: Vec<u32> = selected.iter().copied().map(mascot_object_id).collect();
    let prototype_of = |object_id: u32| {
        mascots
            .iter()
            .find(|(_, mascot_id, _)| mascot_object_id(*mascot_id) == object_id)
            .map(|(_, _, prototype_id)| *prototype_id)
    };

    let mut ids = selected.clone();
    if all || filter_other || filter_same_type {
        ids = mascots
            .iter()
            .filter(|(env_id, _, _)| environments.is_empty() || environments.contains(env_id))
            .map(|(_, mascot_id, _)| mascot_object_id(*mascot_id))
            .collect();

        if filter_other {
            ids.retain(|id| !selected.contains(id));
        } else if filter_same_type {
            let Some(prototype) = selected.first().copied().and_then(prototype_of) else {
                return Vec::new();
            };
            ids.retain(|id| prototype_of(*id) == Some(prototype));
        }
    }
    ids.dedup();
    ids
}

fn dismiss(client: &Client, args: &DismissArgs) -> Result<i32> {
    let envs = matching_environments(&client.session.environments, &args.environment);
    let ids: Vec<u32> = if args.select || (args.id.is_none() && !args.all) {
        match select_position(client, &args.environment, "Select mascot to dismiss.")? {
            SelectionOutcome::Done(pick) if pick.mascot_id != 0 => {
                vec![mascot_object_id(pick.mascot_id)]
            }
            SelectionOutcome::Done(_) => {
                println!("Mascot not found");
                return Ok(1);
            }
            SelectionOutcome::Cancelled => return Ok(0),
            SelectionOutcome::Failed => return Ok(1),
        }
    } else if let Some(id) = args.id.as_ref().and_then(|s| s.parse().ok()) {
        vec![mascot_object_id(id)]
    } else {
        Vec::new()
    };

    let env_ids: Vec<u32> = envs.iter().map(|env| env.id).collect();
    let ids = dismissal_targets(
        &ids,
        &client.session.mascots,
        &env_ids,
        args.all,
        args.filter_other,
        args.filter_same_type,
    );
    for id in ids {
        client.send_with_object(Message::Dispose, id, &[])?;
    }
    Ok(0)
}

fn set_behavior(client: &Client, args: &SetBehaviorArgs) -> Result<i32> {
    let id = if args.select || args.id.is_none() {
        match select_position(client, &[], "Select mascot to set behavior for.")? {
            SelectionOutcome::Done(pick) if pick.mascot_id != 0 => mascot_object_id(pick.mascot_id),
            SelectionOutcome::Done(_) => {
                println!("Mascot not found");
                return Ok(1);
            }
            SelectionOutcome::Cancelled => return Ok(0),
            SelectionOutcome::Failed => return Ok(1),
        }
    } else if let Some(id) = args.id.as_ref().and_then(|s| s.parse().ok()) {
        mascot_object_id(id)
    } else {
        println!("Invalid ID");
        return Ok(1);
    };
    client.send_with_object(
        Message::ApplyBehavior {
            behavior: args.behavior_name.clone(),
        },
        id,
        &[],
    )?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// La GUI y el CLI Python usan `-s` para selección interactiva. Un global
    /// `--socket` con la misma corta hacía que clap interpretara `-s` como una
    /// ruta de socket y ni siquiera llegara a abrir la superposición.
    #[test]
    fn short_s_is_select_not_socket() {
        let cli = Cli::try_parse_from(["shimejictl", "mascot", "dismiss", "-s"]).unwrap();
        assert!(cli.socket.is_none());
        let Command::Mascot(args) = cli.command else {
            panic!("expected mascot command");
        };
        let MascotAction::Dismiss(args) = args.action else {
            panic!("expected dismiss action");
        };
        assert!(args.select);

        let cli = Cli::try_parse_from(["shimejictl", "mascot", "summon", "-s", "Cat"]).unwrap();
        assert!(cli.socket.is_none());
        let Command::Mascot(args) = cli.command else {
            panic!("expected mascot command");
        };
        let MascotAction::Summon(args) = args.action else {
            panic!("expected summon action");
        };
        assert!(args.select);
        assert_eq!(args.name, "Cat");
    }

    #[test]
    fn dismiss_filters_parse_together_with_select() {
        let cli = Cli::try_parse_from([
            "shimejictl",
            "mascot",
            "dismiss",
            "-s",
            "-o",
            "--filter-same-type",
        ])
        .unwrap();
        let Command::Mascot(args) = cli.command else {
            panic!("expected mascot command");
        };
        let MascotAction::Dismiss(args) = args.action else {
            panic!("expected dismiss action");
        };
        assert!(args.select);
        assert!(args.filter_other);
        assert!(args.filter_same_type);
    }

    #[test]
    fn socket_uses_uppercase_short_flag() {
        let cli = Cli::try_parse_from([
            "shimejictl",
            "-S",
            "/tmp/shimeji.sock",
            "mascot",
            "dismiss",
            "--select",
        ])
        .unwrap();
        assert_eq!(
            cli.socket.as_deref(),
            Some(std::path::Path::new("/tmp/shimeji.sock"))
        );
        let Command::Mascot(args) = cli.command else {
            panic!("expected mascot command");
        };
        let MascotAction::Dismiss(args) = args.action else {
            panic!("expected dismiss action");
        };
        assert!(args.select);
    }

    fn mascots() -> Vec<(u32, u32, u32)> {
        // (entorno, mascota, prototipo)
        vec![(1, 1, 10), (1, 2, 10), (1, 3, 20), (2, 4, 10)]
    }

    #[test]
    fn dismiss_one_keeps_only_the_selection() {
        let ids = dismissal_targets(&[2], &mascots(), &[], false, false, false);
        assert_eq!(ids, vec![mascot_object_id(2)]);
    }

    #[test]
    fn dismiss_others_excludes_the_selected_mascot() {
        let ids = dismissal_targets(&[2], &mascots(), &[], false, true, false);
        assert_eq!(
            ids,
            vec![
                mascot_object_id(1),
                mascot_object_id(3),
                mascot_object_id(4),
            ]
        );
    }

    #[test]
    fn dismiss_same_type_keeps_the_selected_prototype() {
        let ids = dismissal_targets(&[2], &mascots(), &[], false, false, true);
        assert_eq!(
            ids,
            vec![
                mascot_object_id(1),
                mascot_object_id(2),
                mascot_object_id(4),
            ]
        );
    }

    #[test]
    fn dismiss_all_respects_the_environment_filter() {
        let ids = dismissal_targets(&[], &mascots(), &[1], true, false, false);
        assert_eq!(
            ids,
            vec![
                mascot_object_id(1),
                mascot_object_id(2),
                mascot_object_id(3),
            ]
        );
    }

    #[test]
    fn dismiss_same_type_without_selection_dismisses_nothing() {
        assert!(dismissal_targets(&[], &mascots(), &[], false, false, true).is_empty());
    }

    #[test]
    fn default_summon_x_stays_inside_the_screen() {
        for width in [1920u32, 800, 128] {
            for _ in 0..64 {
                let x = random_summon_x(width);
                assert!((64..=width as i32 - 64).contains(&x), "x={x} width={width}");
            }
        }
        assert_eq!(random_summon_x(64), 32);
    }
}
