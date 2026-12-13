mod audio;
mod config;
mod dsp;
mod render;
mod tap;
mod touchbar;

use anyhow::{bail, Context, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, queue,
    style::ResetColor,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{stdout, BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const USAGE: &str = "\
macava - terminal audio visualizer for macOS

By default visualizes everything the Mac is playing (macOS 14.2+).

USAGE: macava [OPTIONS]

OPTIONS:
  -l, --list             List audio sources and exit
  -d, --device <NAME>    Visualize an input device instead of system audio
                         (case-insensitive substring), e.g. 'microphone';
                         'system' forces system audio

  -w, --bar-width <N>    Bar width in columns          [default: 2]
  -g, --gap <N>          Gap between bars in columns   [default: 1]
  -f, --fps <N>          Frames per second             [default: 60]
      --low <HZ>         Lowest frequency shown        [default: 50]
      --high <HZ>        Highest frequency shown       [default: 12000]
  -t, --touchbar         Show the visualizer on the Touch Bar instead
                         (bar width and gap count as 2 points each)
  -p, --probe            Print capture levels for 5 s (troubleshooting)
  -m, --monstercat       Smooth bars into each other
  -c, --colors <HEX,..>  Gradient bottom->top, e.g. '#8ec07c,#fabd2f,#fb4934'
      --config <PATH>    Config file      [default: ~/.config/macava/config.toml]
      --write-config     Write a commented config file and exit
  -h, --help             Show this help

Defaults come from the config file if there is one; flags override it.

KEYS: q / Esc quit, m toggle monstercat, r reconnect system audio";

struct Args {
    list: bool,
    probe: bool,
    touchbar: bool,
    device: Option<String>,
    bar_width: u16,
    gap: u16,
    fps: u32,
    low: f32,
    high: f32,
    monstercat: bool,
    colors: Vec<render::Rgb>,
    truecolor: Option<bool>,
}

fn parse_colors<S: AsRef<str>>(list: &[S]) -> Result<Vec<render::Rgb>> {
    list.iter()
        .map(|c| {
            let c = c.as_ref();
            render::parse_hex(c).with_context(|| format!("bad colour {c:?} (want #rrggbb)"))
        })
        .collect()
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        list: false,
        probe: false,
        touchbar: false,
        device: None,
        bar_width: 2,
        gap: 1,
        fps: 60,
        low: 50.0,
        high: 12_000.0,
        monstercat: false,
        colors: parse_colors(&["#8ec07c", "#b8bb26", "#fabd2f", "#fe8019", "#fb4934"])?,
        truecolor: None,
    };

    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        std::process::exit(0);
    }
    let explicit = argv
        .iter()
        .position(|a| a == "--config")
        .map(|i| argv.get(i + 1).map(PathBuf::from).context("--config needs a value"))
        .transpose()?;
    let path = match &explicit {
        Some(p) => p.clone(),
        None => config::default_path().context("cannot find home directory")?,
    };
    if argv.iter().any(|a| a == "--write-config") {
        config::write_template(&path)?;
        std::process::exit(0);
    }

    let cfg = config::load(&path, explicit.is_some())?;
    let in_cfg = |e: anyhow::Error| e.context(format!("in {}", path.display()));
    a.device = cfg.device.filter(|d| !d.is_empty());
    a.bar_width = cfg.bar_width.unwrap_or(a.bar_width);
    a.gap = cfg.gap.unwrap_or(a.gap);
    a.fps = cfg.fps.unwrap_or(a.fps);
    a.low = cfg.low.unwrap_or(a.low);
    a.high = cfg.high.unwrap_or(a.high);
    a.monstercat = cfg.monstercat.unwrap_or(a.monstercat);
    a.truecolor = cfg.truecolor;
    if let Some(c) = &cfg.colors {
        a.colors = parse_colors(c).map_err(in_cfg)?;
    }

    let mut it = argv.into_iter();
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-l" | "--list" => a.list = true,
            "-p" | "--probe" => a.probe = true,
            "-t" | "--touchbar" => a.touchbar = true,
            "-d" | "--device" => a.device = Some(val("--device")?),
            "-w" | "--bar-width" => a.bar_width = val("--bar-width")?.parse()?,
            "-g" | "--gap" => a.gap = val("--gap")?.parse()?,
            "-f" | "--fps" => a.fps = val("--fps")?.parse()?,
            "--low" => a.low = val("--low")?.parse()?,
            "--high" => a.high = val("--high")?.parse()?,
            "-m" | "--monstercat" => a.monstercat = true,
            "-c" | "--colors" => {
                let raw = val("--colors")?;
                a.colors = parse_colors(&raw.split(',').collect::<Vec<_>>())?;
            }
            "--config" => {
                val("--config")?; // already handled above
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    if a.bar_width == 0 || a.fps == 0 || a.colors.is_empty() {
        bail!("bar_width, fps and colors must be non-empty / non-zero");
    }
    if !(a.low > 0.0 && a.high > a.low) {
        bail!("need 0 < low < high (got low {}, high {})", a.low, a.high);
    }
    if a.device.as_deref().is_some_and(|d| d.eq_ignore_ascii_case("system")) {
        a.device = None;
    }
    Ok(a)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    if args.list {
        return audio::list_devices();
    }

    let fft_size = 4096;
    let mut capture = match args.device.as_deref() {
        None => audio::Capture::start_system(fft_size * 2)?,
        Some(name) => audio::Capture::start(Some(name), fft_size * 2)?,
    };

    if args.probe {
        return probe(&mut capture, fft_size);
    }

    let truecolor = args.truecolor.unwrap_or_else(|| {
        std::env::var("COLORTERM")
            .map(|v| v.contains("truecolor") || v.contains("24bit"))
            .unwrap_or(false)
    });
    let style = render::Style {
        bar_width: args.bar_width,
        gap: args.gap,
        gradient: args.colors.clone(),
        truecolor,
    };

    let mut analyzer = dsp::Analyzer::new(
        fft_size,
        capture.sample_rate as f32,
        args.low,
        args.high,
        args.fps as f32,
    );
    analyzer.monstercat = args.monstercat;

    if args.touchbar {
        let layout = touchbar::Layout {
            bar_width: args.bar_width as f64 * 2.0,
            gap: args.gap as f64 * 2.0,
        };
        return touchbar::run(&mut capture, &mut analyzer, &args.colors, layout, args.fps);
    }

    terminal::enable_raw_mode()?;
    let mut out = BufWriter::with_capacity(1 << 16, stdout());
    execute!(out, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    let result = run(&mut out, &mut capture, &mut analyzer, &style, args.fps, fft_size);
    restore_terminal();
    result
}

fn run(
    out: &mut impl Write,
    capture: &mut audio::Capture,
    analyzer: &mut dsp::Analyzer,
    style: &render::Style,
    fps: u32,
    fft_size: usize,
) -> Result<()> {
    let frame = Duration::from_secs_f64(1.0 / fps as f64);
    let (mut w, mut h) = terminal::size()?;
    analyzer.set_bars(style.bar_count(w));
    let mut samples = vec![0.0f32; fft_size];

    loop {
        let start = Instant::now();

        while event::poll(Duration::ZERO)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => match k.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(())
                    }
                    KeyCode::Char('m') => analyzer.monstercat = !analyzer.monstercat,
                    KeyCode::Char('r') => capture.reconnect(),
                    _ => {}
                },
                Event::Resize(nw, nh) => {
                    (w, h) = (nw, nh);
                    analyzer.set_bars(style.bar_count(w));
                    queue!(out, Clear(ClearType::All))?;
                }
                _ => {}
            }
        }

        if capture.maintain() {
            analyzer.set_sample_rate(capture.sample_rate as f32);
        }
        capture.ring.lock().expect("audio thread panicked").snapshot(&mut samples);
        let bars = analyzer.process(&samples);
        render::draw(out, bars, w, h, style)?;

        if let Some(rest) = frame.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

fn restore_terminal() {
    let mut o = stdout();
    let _ = execute!(o, ResetColor, Show, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
}

fn probe(capture: &mut audio::Capture, fft_size: usize) -> Result<()> {
    println!("capturing at {} Hz", capture.sample_rate);
    let mut samples = vec![0.0f32; fft_size];
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(500));
        if capture.maintain() {
            println!("output changed: now capturing at {} Hz", capture.sample_rate);
        }
        capture.ring.lock().expect("audio thread panicked").snapshot(&mut samples);
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        println!("rms {rms:.5}  peak {peak:.5}");
    }
    println!("(all zeros while audio plays usually means the terminal lacks\n audio recording permission: System Settings > Privacy & Security)");
    Ok(())
}
