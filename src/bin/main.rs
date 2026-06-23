#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

use embedded_graphics::draw_target::DrawTarget;
use embedded_graphics::geometry::{Point, Size};
use embedded_graphics::mono_font::ascii::{FONT_6X10, FONT_7X13, FONT_7X13_BOLD};
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::pixelcolor::{Rgb565, RgbColor};
use embedded_graphics::prelude::{Primitive, WebColors};
use embedded_graphics::primitives::{Line, PrimitiveStyle, Rectangle};
use embedded_graphics::text::Text;
use embedded_graphics::Drawable;
use embedded_hal_bus::spi::ExclusiveDevice;
use embassy_net::dns::DnsSocket;
use embassy_net::tcp::client::{TcpClient, TcpClientState};
use embassy_net::{Config as NetConfig, DhcpConfig, StackResources};
use embassy_time::{with_timeout, Duration as EmbassyDuration, Timer};
use esp_hal::clock::CpuClock;
use esp_hal::delay::Delay;
use esp_hal::gpio::{DriveMode, Level, Output, OutputConfig};
use esp_hal::ledc::{channel, channel::ChannelIFace, timer, timer::TimerIFace, Ledc, LSGlobalClkSource, LowSpeed};
use esp_hal::spi::master::Config;
use esp_hal::spi::master::Spi;
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_radio::wifi::{sta::StationConfig, Config as WifiConfig};
use heapless::{String, Vec};
use mipidsi::interface::SpiInterface;
use mipidsi::models::ST7796;
use mipidsi::options::{ColorOrder, Orientation, Rotation};
use mipidsi::Builder;
use reqwless::client::{HttpClient, TlsConfig, TlsVerify};
use reqwless::headers::ContentType;
use reqwless::request::{Method, RequestBuilder};
use static_cell::StaticCell;

use core::fmt::Write as FmtWrite;

#[path = "../constants.rs"]
mod constants;

const STOP_COUNT: usize = 3;
const MAX_DEPARTURES: usize = 10;
const MAX_DISPLAY_DEPARTURES: usize = 6;
const TLS_BUFFER_SIZE: usize = 8192;
const HTTP_RESPONSE_SIZE: usize = 32768;
const ENTUR_REQUEST_SIZE: usize = 2048;
const TRACKED_STOPS_JSON: &str = env!("HOPON_TRACKED_STOPS_JSON");
const MAX_FILTER_RULES: usize = 16;
const MAX_DIRECTIONS_PER_RULE: usize = 4;
const MAX_LINE_COLORS: usize = 32;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

extern crate alloc;

// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

#[allow(
    clippy::large_stack_frames,
    reason = "it's not unusual to allocate larger buffers etc. in main"
)]
#[esp_rtos::main]
async fn main(spawner: embassy_executor::Spawner) {
    // generator version: 1.3.0
    // generator parameters: --chip esp32 -o esp32-wroom-32e -o unstable-hal -o alloc -o wifi

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    let tracked_stops = load_tracked_stops();

    let mut delay = Delay::new();

    // The following pins are used to bootstrap the chip. They are available
    // for use, but check the datasheet of the module for more information on them.
    // - GPIO0
    // - GPIO2
    // - GPIO5
    // - GPIO12
    // - GPIO15
    // These GPIO pins are in use by some feature of the module and should not be used.
    let _ = peripherals.GPIO6;
    let _ = peripherals.GPIO7;
    let _ = peripherals.GPIO8;
    let _ = peripherals.GPIO9;
    let _ = peripherals.GPIO10;
    let _ = peripherals.GPIO11;
    let _ = peripherals.GPIO16;
    let _ = peripherals.GPIO20;

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 98768);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_interrupt =
        esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_interrupt.software_interrupt0);

    let (mut wifi_controller, interfaces) =
        esp_radio::wifi::new(peripherals.WIFI, Default::default())
            .expect("Failed to initialize Wi-Fi controller");

    let station_config = WifiConfig::Station(StationConfig::default()
        .with_ssid(constants::WIFI_SSID)
        .with_password(constants::WIFI_PASSWORD.into())
    );

    esp_println::println!("Connecting to Wi-Fi...");
    wifi_controller
        .set_config(&station_config)
        .expect("Failed to set Wifi configuration");

    wifi_controller
        .connect_async()
        .await
        .expect("Failed to connect to Wifi");
    esp_println::println!("Wi-Fi connected");

    static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();

    let net_config = NetConfig::dhcpv4(DhcpConfig::default());
    let seed = 1234;

    let (stack, runner) = embassy_net::new(
        interfaces.station,
        net_config,
        RESOURCES.init(StackResources::<3>::new()),
        seed,
    );

    spawner.spawn(net_task(runner).unwrap());

    esp_println::println!("Waiting for DHCP...");
    stack.wait_config_up().await;

    esp_println::println!("Network is up");
    for stop in &tracked_stops.tracked_stops {
        esp_println::println!("Tracking {} ({})", stop.header, stop.stop_id);
    }

    // Backlight via LEDC PWM on GPIO27.
    let brightness = tracked_stops.brightness.unwrap_or(50).min(100);
    let mut ledc = Ledc::new(peripherals.LEDC);
    ledc.set_global_slow_clock(LSGlobalClkSource::APBClk);
    let mut bl_timer = ledc.timer::<LowSpeed>(timer::Number::Timer0);
    bl_timer
        .configure(timer::config::Config {
            duty: timer::config::Duty::Duty8Bit,
            clock_source: timer::LSClockSource::APBClk,
            frequency: Rate::from_khz(5),
        })
        .unwrap();
    let mut bl_channel = ledc.channel(channel::Number::Channel0, peripherals.GPIO27);
    bl_channel
        .configure(channel::config::Config {
            timer: &bl_timer,
            duty_pct: brightness,
            drive_mode: DriveMode::PushPull,
        })
        .unwrap();

    let spi_bus = Spi::new(
        peripherals.SPI2,
        Config::default().with_frequency(Rate::from_mhz(10)).with_mode(Mode::_0),
    ).unwrap()
        .with_sck(peripherals.GPIO14)
        .with_mosi(peripherals.GPIO13)
        .with_miso(peripherals.GPIO12);

    let lcd_cs = Output::new(
        peripherals.GPIO15,
        Level::High,
        OutputConfig::default(),
    );

    // LCD data/command: GPIO2
    let lcd_dc = Output::new(
        peripherals.GPIO2,
        Level::Low,
        OutputConfig::default(),
    );

    // Wrap SPI bus + CS pin as one SPI device.
    let spi_device = ExclusiveDevice::new_no_delay(spi_bus, lcd_cs).unwrap();

    let mut display_buffer = [0_u8; 512];

    let di = SpiInterface::new(
        spi_device,
        lcd_dc,
        &mut display_buffer,
    );

    let mut display = Builder::new(ST7796, di)
        .display_size(320, 480)
        .color_order(ColorOrder::Rgb)
        .orientation(Orientation::new().rotate(Rotation::Deg90).flip_horizontal())
        .init(&mut delay)
        .unwrap();

    let theme = theme_for(tracked_stops.theme);
    let line_colors: &[LineColor<'_>] = tracked_stops
        .line_colors
        .as_ref()
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    display.clear(theme.background).unwrap();

    let header_style = MonoTextStyle::new(&FONT_7X13_BOLD, theme.foreground);
    let text_style = MonoTextStyle::new(&FONT_7X13_BOLD, theme.foreground);
    let dim_text_style = MonoTextStyle::new(&FONT_7X13, theme.dim);
    let badge_text_style = MonoTextStyle::new(&FONT_7X13_BOLD, theme.badge_text);
    let time_style = MonoTextStyle::new(&FONT_6X10, theme.dim);
    let status_style = MonoTextStyle::new(&FONT_6X10, theme.dim);

    static TCP_STATE: StaticCell<TcpClientState<1, 4096, 4096>> = StaticCell::new();
    static TLS_READ_BUFFER: StaticCell<[u8; TLS_BUFFER_SIZE]> = StaticCell::new();
    static TLS_WRITE_BUFFER: StaticCell<[u8; TLS_BUFFER_SIZE]> = StaticCell::new();
    static HTTP_RESPONSE_BUFFER: StaticCell<[u8; HTTP_RESPONSE_SIZE]> = StaticCell::new();

    let tcp_state = TCP_STATE.init(TcpClientState::<1, 4096, 4096>::new());
    let mut tcp_client = TcpClient::new(stack, tcp_state);
    tcp_client.set_timeout(Some(EmbassyDuration::from_secs(10)));

    let dns_socket = DnsSocket::new(stack);
    let tls_read_buffer = TLS_READ_BUFFER.init([0; TLS_BUFFER_SIZE]);
    let tls_write_buffer = TLS_WRITE_BUFFER.init([0; TLS_BUFFER_SIZE]);
    let http_response_buffer = HTTP_RESPONSE_BUFFER.init([0; HTTP_RESPONSE_SIZE]);
    let mut board = DepartureBoard::new(&tracked_stops);
    draw_static_layout(&mut display, header_style, theme.grid, &board).unwrap();
    draw_full_board_content(
        &mut display,
        text_style,
        dim_text_style,
        badge_text_style,
        time_style,
        theme.background,
        line_colors,
        &board,
    )
    .unwrap();
    draw_status(&mut display, status_style, theme.background, "Waiting for first update").unwrap();

    loop {
        match fetch_departures(
            &tcp_client,
            &dns_socket,
            tls_read_buffer,
            tls_write_buffer,
            http_response_buffer,
            &tracked_stops,
        )
        .await
        {
            Ok(next_board) => {
                esp_println::println!("Fetched Entur departures");
                draw_changed_board_content(
                    &mut display,
                    text_style,
                    dim_text_style,
                    badge_text_style,
                    time_style,
                    theme.background,
                    line_colors,
                    &board,
                    &next_board,
                )
                .unwrap();
                board = next_board;
                draw_status(&mut display, status_style, theme.background, "Updated").unwrap();
            }
            Err(error) => {
                match error {
                    FetchError::HttpStatus(status) => {
                        esp_println::println!("Fetch failed: HTTP {}", status);
                    }
                    FetchError::Timeout(stage) => {
                        esp_println::println!("Fetch failed: timeout during {}", stage);
                    }
                    other => esp_println::println!("Fetch failed: {:?}", other),
                }
                draw_status(&mut display, status_style, theme.background, "Update failed").unwrap();
            }
        }

        Timer::after_secs(constants::POLL_INTERVAL_SECS).await;
    }

    // for inspiration have a look at the examples at https://github.com/esp-rs/esp-hal/tree/esp-hal-v1.1.0/examples
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static,
    esp_radio::wifi::Interface<'static>>) -> ! {
    runner.run().await
}

#[derive(Debug)]
enum FetchError {
    GraphQl,
    Http,
    HttpStatus(u16),
    JsonParse,
    RequestBuild,
    Timeout(&'static str),
}

#[derive(serde::Deserialize)]
struct TrackedStopsConfig<'a> {
    #[serde(rename = "trackedStops")]
    #[serde(borrow)]
    tracked_stops: Vec<TrackedStop<'a>, STOP_COUNT>,
    #[serde(borrow)]
    filter: Option<FilterConfig<'a>>,
    /// "light" or "dark"; defaults to light
    theme: Option<&'a str>,
    /// Backlight brightness, 0–100 percent; defaults to 50
    brightness: Option<u8>,
    /// Per-line badge colors (palette name or #rrggbb)
    #[serde(rename = "lineColors")]
    #[serde(borrow)]
    line_colors: Option<Vec<LineColor<'a>, MAX_LINE_COLORS>>,
}

#[derive(serde::Deserialize)]
struct LineColor<'a> {
    line: &'a str,
    color: &'a str,
}

#[derive(Clone, Copy, serde::Deserialize)]
struct TrackedStop<'a> {
    header: &'a str,
    #[serde(rename = "stopId")]
    stop_id: &'a str,
}

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum FilterMode {
    All,
    Whitelist,
    Blacklist,
}

#[derive(serde::Deserialize)]
struct LineRule<'a> {
    line: &'a str,
    #[serde(borrow)]
    directions: Option<Vec<&'a str, MAX_DIRECTIONS_PER_RULE>>,
}

#[derive(serde::Deserialize)]
struct FilterConfig<'a> {
    mode: FilterMode,
    #[serde(borrow)]
    rules: Vec<LineRule<'a>, MAX_FILTER_RULES>,
}

struct Departure {
    line: String<8>,
    minutes: String<8>,
    time: String<5>,
    destination: String<40>,
    realtime: bool,
}

impl Departure {
    fn new() -> Self {
        Self {
            line: String::new(),
            minutes: String::new(),
            time: String::new(),
            destination: String::new(),
            realtime: false,
        }
    }

    fn same_as(&self, other: &Self) -> bool {
        self.line == other.line
            && self.minutes == other.minutes
            && self.time == other.time
            && self.destination == other.destination
            && self.realtime == other.realtime
    }
}

struct StopDepartures {
    header: String<24>,
    departures: [Departure; MAX_DEPARTURES],
    len: usize,
}

impl StopDepartures {
    fn new(header: &str) -> Self {
        let mut stop = Self {
            header: String::new(),
            departures: core::array::from_fn(|_| Departure::new()),
            len: 0,
        };
        push_ascii_truncated(&mut stop.header, header, 24);
        stop
    }

    fn clear(&mut self) {
        self.len = 0;
        for departure in &mut self.departures {
            departure.line.clear();
            departure.minutes.clear();
            departure.time.clear();
            departure.destination.clear();
            departure.realtime = false;
        }
    }

    fn push(&mut self, call: &EstimatedCall<'_>, current_utc_minutes: u16) {
        if self.len >= MAX_DEPARTURES {
            return;
        }

        let Some(line) = call
            .service_journey
            .as_ref()
            .and_then(|journey| journey.journey_pattern.as_ref())
            .and_then(|pattern| pattern.line.as_ref())
            .and_then(|line| line.public_code)
        else {
            return;
        };

        let destination = call
            .destination_display
            .as_ref()
            .and_then(|destination| destination.front_text)
            .unwrap_or("");

        let minutes_until = call
            .expected_departure_time
            .or(call.aimed_departure_time)
            .and_then(|timestamp| minutes_until_departure(timestamp, current_utc_minutes));
        let departure_time = call
            .expected_departure_time
            .or(call.aimed_departure_time)
            .and_then(extract_clock_time)
            .unwrap_or("--:--");

        let departure = &mut self.departures[self.len];
        push_ascii_truncated(&mut departure.line, line, 8);
        write_minutes(&mut departure.minutes, minutes_until);
        push_ascii_truncated(&mut departure.time, departure_time, 5);
        push_ascii_truncated(&mut departure.destination, destination, 20);
        departure.realtime = call.realtime.unwrap_or(false);
        self.len += 1;
    }

    fn displayed_departure(&self, row: usize) -> Option<&Departure> {
        if row < self.len.min(MAX_DISPLAY_DEPARTURES) {
            self.departures.get(row)
        } else {
            None
        }
    }
}

struct DepartureBoard {
    stops: [StopDepartures; STOP_COUNT],
}

impl DepartureBoard {
    fn new(config: &TrackedStopsConfig<'_>) -> Self {
        Self {
            stops: core::array::from_fn(|index| {
                StopDepartures::new(config.tracked_stops[index].header)
            }),
        }
    }
}

#[derive(serde::Deserialize)]
struct EnturResponse<'a> {
    #[serde(borrow)]
    data: Option<EnturData<'a>>,
    #[serde(borrow)]
    errors: Option<Vec<GraphQlError<'a>, 4>>,
}

#[derive(serde::Deserialize)]
struct GraphQlError<'a> {
    message: Option<&'a str>,
}

#[derive(serde::Deserialize)]
struct EnturData<'a> {
    #[serde(borrow)]
    solsiden: StopPlace<'a>,
    #[serde(rename = "dyreHalsesGate")]
    #[serde(borrow)]
    dyre_halses_gate: StopPlace<'a>,
    #[serde(borrow)]
    brattora: StopPlace<'a>,
}

#[derive(serde::Deserialize)]
struct StopPlace<'a> {
    #[serde(rename = "estimatedCalls")]
    #[serde(borrow)]
    estimated_calls: Vec<EstimatedCall<'a>, MAX_DEPARTURES>,
}

#[derive(serde::Deserialize)]
struct EstimatedCall<'a> {
    realtime: Option<bool>,
    #[serde(rename = "aimedDepartureTime")]
    aimed_departure_time: Option<&'a str>,
    #[serde(rename = "expectedDepartureTime")]
    expected_departure_time: Option<&'a str>,
    #[serde(rename = "destinationDisplay")]
    #[serde(borrow)]
    destination_display: Option<DestinationDisplay<'a>>,
    #[serde(rename = "serviceJourney")]
    #[serde(borrow)]
    service_journey: Option<ServiceJourney<'a>>,
}

#[derive(serde::Deserialize)]
struct DestinationDisplay<'a> {
    #[serde(rename = "frontText")]
    front_text: Option<&'a str>,
}

#[derive(serde::Deserialize)]
struct ServiceJourney<'a> {
    #[serde(rename = "journeyPattern")]
    #[serde(borrow)]
    journey_pattern: Option<JourneyPattern<'a>>,
}

#[derive(serde::Deserialize)]
struct JourneyPattern<'a> {
    #[serde(borrow)]
    line: Option<LineInfo<'a>>,
}

#[derive(serde::Deserialize)]
struct LineInfo<'a> {
    #[serde(rename = "publicCode")]
    public_code: Option<&'a str>,
    #[serde(rename = "transportMode")]
    transport_mode: Option<&'a str>,
}

fn load_tracked_stops() -> TrackedStopsConfig<'static> {
    let (config, _) = serde_json_core::from_str::<TrackedStopsConfig<'static>>(TRACKED_STOPS_JSON)
        .expect("Failed to parse tracked_stops.json");

    assert!(
        config.tracked_stops.len() == STOP_COUNT,
        "tracked_stops.json must contain exactly three tracked stops"
    );

    config
}

fn build_entur_request(
    target: &mut String<ENTUR_REQUEST_SIZE>,
    tracked_stops: &TrackedStopsConfig<'_>,
) -> Result<(), FetchError> {
    target.clear();

    write!(
        target,
        r#"{{"query":"query Departures($stop0: String!, $stop1: String!, $stop2: String!) {{ solsiden: stopPlace(id: $stop0) {{ estimatedCalls(timeRange: 3600, numberOfDepartures: 10) {{ realtime aimedDepartureTime expectedDepartureTime destinationDisplay {{ frontText }} serviceJourney {{ journeyPattern {{ line {{ publicCode transportMode }} }} }} }} }} dyreHalsesGate: stopPlace(id: $stop1) {{ estimatedCalls(timeRange: 3600, numberOfDepartures: 10) {{ realtime aimedDepartureTime expectedDepartureTime destinationDisplay {{ frontText }} serviceJourney {{ journeyPattern {{ line {{ publicCode transportMode }} }} }} }} }} brattora: stopPlace(id: $stop2) {{ estimatedCalls(timeRange: 3600, numberOfDepartures: 10) {{ realtime aimedDepartureTime expectedDepartureTime destinationDisplay {{ frontText }} serviceJourney {{ journeyPattern {{ line {{ publicCode transportMode }} }} }} }} }} }}","variables":{{"stop0":"{}","stop1":"{}","stop2":"{}"}}}}"#,
        tracked_stops.tracked_stops[0].stop_id,
        tracked_stops.tracked_stops[1].stop_id,
        tracked_stops.tracked_stops[2].stop_id,
    )
    .map_err(|_| FetchError::RequestBuild)
}

async fn fetch_departures(
    tcp_client: &TcpClient<'static, 1, 4096, 4096>,
    dns_socket: &DnsSocket<'static>,
    tls_read_buffer: &mut [u8],
    tls_write_buffer: &mut [u8],
    response_buffer: &mut [u8],
    tracked_stops: &TrackedStopsConfig<'_>,
) -> Result<DepartureBoard, FetchError> {
    let headers = [
        ("ET-Client-Name", constants::ENTUR_CLIENT_NAME),
        ("Accept", "application/json"),
    ];
    let mut entur_request: String<ENTUR_REQUEST_SIZE> = String::new();
    build_entur_request(&mut entur_request, tracked_stops)?;
    esp_println::println!(
        "Entur request bytes: {}, stops: {}, {}, {}",
        entur_request.len(),
        tracked_stops.tracked_stops[0].stop_id,
        tracked_stops.tracked_stops[1].stop_id,
        tracked_stops.tracked_stops[2].stop_id,
    );

    let tls = TlsConfig::new(0x1234_5678, tls_read_buffer, tls_write_buffer, TlsVerify::None);
    let mut client = HttpClient::new_with_tls(tcp_client, dns_socket, tls);

    esp_println::println!("Entur: opening HTTPS request...");

    let mut request = with_timeout(
        EmbassyDuration::from_secs(15),
        client.request(Method::POST, constants::ENTUR_ENDPOINT),
    )
        .await
        .map_err(|_| FetchError::Timeout("open"))?
        .map_err(|_| FetchError::Http)?
        .headers(&headers)
        .content_type(ContentType::ApplicationJson)
        .body(entur_request.as_bytes());
    esp_println::println!("Entur: request opened, sending body...");

    let response = with_timeout(EmbassyDuration::from_secs(20), request.send(response_buffer))
        .await
        .map_err(|_| FetchError::Timeout("send"))?
        .map_err(|_| FetchError::Http)?;
    esp_println::println!("Entur HTTP status: {}", response.status.0);

    if !response.status.is_successful() {
        return Err(FetchError::HttpStatus(response.status.0));
    }

    let current_utc_minutes = response
        .headers()
        .find_map(|(name, value)| {
            if name.eq_ignore_ascii_case("date") {
                parse_http_date_utc_minutes(value)
            } else {
                None
            }
        })
        .unwrap_or(0);

    esp_println::println!("Entur: reading response body...");
    let body = with_timeout(EmbassyDuration::from_secs(20), response.body().read_to_end())
        .await
        .map_err(|_| FetchError::Timeout("body"))?
        .map_err(|_| FetchError::Http)?;
    esp_println::println!("Entur response bytes: {}", body.len());
    let (entur_response, _) =
        serde_json_core::from_slice::<EnturResponse<'_>>(body).map_err(|_| FetchError::JsonParse)?;

    if let Some(errors) = entur_response.errors.as_ref() {
        if let Some(error) = errors.first() {
            esp_println::println!("Entur GraphQL error: {}", error.message.unwrap_or("unknown"));
        }
        return Err(FetchError::GraphQl);
    }

    if entur_response.data.is_none() {
        return Err(FetchError::JsonParse);
    }

    Ok(build_board(&entur_response, current_utc_minutes, tracked_stops))
}

fn build_board(
    response: &EnturResponse<'_>,
    current_utc_minutes: u16,
    tracked_stops: &TrackedStopsConfig<'_>,
) -> DepartureBoard {
    let mut board = DepartureBoard::new(tracked_stops);
    let data = response.data.as_ref().expect("Entur response missing data");

    esp_println::println!(
        "Entur counts raw: {}/{}/{}",
        data.solsiden.estimated_calls.len(),
        data.dyre_halses_gate.estimated_calls.len(),
        data.brattora.estimated_calls.len()
    );

    fill_stop(&mut board.stops[0], &data.solsiden, current_utc_minutes, tracked_stops);
    fill_stop(
        &mut board.stops[1],
        &data.dyre_halses_gate,
        current_utc_minutes,
        tracked_stops,
    );
    fill_stop(&mut board.stops[2], &data.brattora, current_utc_minutes, tracked_stops);

    esp_println::println!(
        "Entur counts shown: {}/{}/{}",
        board.stops[0].len,
        board.stops[1].len,
        board.stops[2].len
    );

    board
}

fn fill_stop(
    target: &mut StopDepartures,
    stop: &StopPlace<'_>,
    current_utc_minutes: u16,
    config: &TrackedStopsConfig<'_>,
) {
    target.clear();

    for call in &stop.estimated_calls {
        if should_show_call(call, config) {
            target.push(call, current_utc_minutes);
        }
    }
}

fn should_show_call(call: &EstimatedCall<'_>, config: &TrackedStopsConfig<'_>) -> bool {
    let Some(line) = call
        .service_journey
        .as_ref()
        .and_then(|journey| journey.journey_pattern.as_ref())
        .and_then(|pattern| pattern.line.as_ref())
    else {
        return false;
    };

    if line.transport_mode != Some("bus") {
        return false;
    }

    let line_code = line.public_code.unwrap_or("");
    let destination = call
        .destination_display
        .as_ref()
        .and_then(|destination| destination.front_text)
        .unwrap_or("");
    let Some(filter) = config.filter.as_ref() else {
        return true;
    };

    let matched_rule = filter
        .rules
        .iter()
        .any(|rule| rule_matches(rule, line_code, destination));

    match filter.mode {
        FilterMode::All => true,
        FilterMode::Whitelist => matched_rule,
        FilterMode::Blacklist => !matched_rule,
    }
}

fn rule_matches(rule: &LineRule<'_>, line: &str, destination: &str) -> bool {
    if rule.line != line {
        return false;
    }

    rule.directions
        .as_ref()
        .is_none_or(|directions| directions.is_empty())
        || rule
            .directions
            .as_ref()
            .is_some_and(|directions| {
                directions
                    .iter()
                    .any(|direction| destination_contains(destination, direction))
            })
}

fn destination_contains(destination: &str, direction: &str) -> bool {
    destination
        .as_bytes()
        .windows(direction.len())
        .any(|window| window.eq_ignore_ascii_case(direction.as_bytes()))
}

fn parse_http_date_utc_minutes(value: &[u8]) -> Option<u16> {
    let hour = parse_two_digits(value.get(17..19)?)?;
    let minute = parse_two_digits(value.get(20..22)?)?;

    Some(hour as u16 * 60 + minute as u16)
}

fn extract_clock_time(timestamp: &str) -> Option<&str> {
    timestamp.get(11..16)
}

fn minutes_until_departure(timestamp: &str, current_utc_minutes: u16) -> Option<u16> {
    let bytes = timestamp.as_bytes();
    let local_hour = parse_two_digits(bytes.get(11..13)?)? as i16;
    let local_minute = parse_two_digits(bytes.get(14..16)?)? as i16;
    let offset_sign = *bytes.get(19)? as char;
    let offset_hour = parse_two_digits(bytes.get(20..22)?)? as i16;
    let offset_minute = parse_two_digits(bytes.get(23..25)?)? as i16;

    let offset = offset_hour * 60 + offset_minute;
    let local_minutes = local_hour * 60 + local_minute;
    let utc_minutes = match offset_sign {
        '+' => local_minutes - offset,
        '-' => local_minutes + offset,
        _ => return None,
    }
    .rem_euclid(24 * 60) as u16;

    Some((utc_minutes + 24 * 60 - current_utc_minutes) % (24 * 60))
}

fn parse_two_digits(bytes: &[u8]) -> Option<u8> {
    let first = bytes.first()?.checked_sub(b'0')?;
    let second = bytes.get(1)?.checked_sub(b'0')?;

    if first > 9 || second > 9 {
        return None;
    }

    Some(first * 10 + second)
}

fn write_minutes(target: &mut String<8>, minutes: Option<u16>) {
    target.clear();

    match minutes {
        Some(0) => {
            let _ = target.push_str("Now");
        }
        Some(minutes) => {
            let _ = write!(target, "{}m", minutes);
        }
        None => {
            let _ = target.push_str("--");
        }
    }
}

fn push_ascii_truncated<const N: usize>(target: &mut String<N>, input: &str, max_chars: usize) {
    target.clear();

    for character in input.chars().take(max_chars) {
        let replacement = ascii_replacement(character);
        let _ = target.push(replacement);
    }
}

fn ascii_replacement(character: char) -> char {
    match character {
        'æ' | 'Æ' => 'a',
        'ø' | 'Ø' => 'o',
        'å' | 'Å' => 'a',
        character if character.is_ascii() => character,
        _ => '?',
    }
}

fn draw_static_layout<D>(
    display: &mut D,
    header_style: MonoTextStyle<'_, Rgb565>,
    grid_color: Rgb565,
    board: &DepartureBoard,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    let grid_style = PrimitiveStyle::with_stroke(grid_color, 1);
    Line::new(Point::new(160, 0), Point::new(160, 304))
        .into_styled(grid_style)
        .draw(display)?;
    Line::new(Point::new(320, 0), Point::new(320, 304))
        .into_styled(grid_style)
        .draw(display)?;
    Line::new(Point::new(0, 25), Point::new(480, 25))
        .into_styled(grid_style)
        .draw(display)?;

    for (column, stop) in board.stops.iter().enumerate() {
        let x = column as i32 * 160 + 4;
        Text::new(&stop.header, Point::new(x, 17), header_style).draw(display)?;
    }

    Ok(())
}

fn draw_full_board_content<D>(
    display: &mut D,
    text_style: MonoTextStyle<'_, Rgb565>,
    dim_text_style: MonoTextStyle<'_, Rgb565>,
    badge_text_style: MonoTextStyle<'_, Rgb565>,
    time_style: MonoTextStyle<'_, Rgb565>,
    background: Rgb565,
    line_colors: &[LineColor<'_>],
    board: &DepartureBoard,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    Rectangle::new(Point::new(1, 26), Size::new(478, 278))
        .into_styled(PrimitiveStyle::with_fill(background))
        .draw(display)?;

    for (column, stop) in board.stops.iter().enumerate() {
        if stop.len == 0 {
            draw_empty_stop(display, column, dim_text_style)?;
        } else {
            for row in 0..stop.len.min(MAX_DISPLAY_DEPARTURES) {
                draw_departure_row(
                    display,
                    column,
                    row,
                    &stop.departures[row],
                    text_style,
                    dim_text_style,
                    badge_text_style,
                    time_style,
                    line_colors,
                )?;
            }
        }
    }

    Ok(())
}

fn draw_changed_board_content<D>(
    display: &mut D,
    text_style: MonoTextStyle<'_, Rgb565>,
    dim_text_style: MonoTextStyle<'_, Rgb565>,
    badge_text_style: MonoTextStyle<'_, Rgb565>,
    time_style: MonoTextStyle<'_, Rgb565>,
    background: Rgb565,
    line_colors: &[LineColor<'_>],
    old_board: &DepartureBoard,
    new_board: &DepartureBoard,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    for column in 0..STOP_COUNT {
        let old_stop = &old_board.stops[column];
        let new_stop = &new_board.stops[column];

        if old_stop.len == 0 && new_stop.len == 0 {
            continue;
        }

        if old_stop.len == 0 || new_stop.len == 0 {
            clear_stop_content(display, column, background)?;

            if new_stop.len == 0 {
                draw_empty_stop(display, column, dim_text_style)?;
            } else {
                for row in 0..new_stop.len.min(MAX_DISPLAY_DEPARTURES) {
                    draw_departure_row(
                        display,
                        column,
                        row,
                        &new_stop.departures[row],
                        text_style,
                        dim_text_style,
                        badge_text_style,
                        time_style,
                        line_colors,
                    )?;
                }
            }

            continue;
        }

        for row in 0..MAX_DISPLAY_DEPARTURES {
            let old_departure = old_stop.displayed_departure(row);
            let new_departure = new_stop.displayed_departure(row);

            if departures_are_same(old_departure, new_departure) {
                continue;
            }

            clear_departure_row(display, column, row, background)?;

            if let Some(departure) = new_departure {
                draw_departure_row(
                    display,
                    column,
                    row,
                    departure,
                    text_style,
                    dim_text_style,
                    badge_text_style,
                    time_style,
                    line_colors,
                )?;
            }
        }
    }

    Ok(())
}

fn departures_are_same(old_departure: Option<&Departure>, new_departure: Option<&Departure>) -> bool {
    match (old_departure, new_departure) {
        (Some(old_departure), Some(new_departure)) => old_departure.same_as(new_departure),
        (None, None) => true,
        _ => false,
    }
}

fn clear_stop_content<D>(display: &mut D, column: usize, background: Rgb565) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    Rectangle::new(Point::new(column as i32 * 160 + 1, 26), Size::new(158, 278))
        .into_styled(PrimitiveStyle::with_fill(background))
        .draw(display)
}

fn draw_empty_stop<D>(
    display: &mut D,
    column: usize,
    dim_text_style: MonoTextStyle<'_, Rgb565>,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    let x = column as i32 * 160 + 5;
    Text::new("No departures", Point::new(x, 52), dim_text_style).draw(display)?;

    Ok(())
}

fn clear_departure_row<D>(display: &mut D, column: usize, row: usize, background: Rgb565) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    let x = column as i32 * 160 + 1;
    let y = 27 + row as i32 * 43;
    Rectangle::new(Point::new(x, y), Size::new(158, 42))
        .into_styled(PrimitiveStyle::with_fill(background))
        .draw(display)
}

fn draw_departure_row<D>(
    display: &mut D,
    column: usize,
    row: usize,
    departure: &Departure,
    text_style: MonoTextStyle<'_, Rgb565>,
    dim_text_style: MonoTextStyle<'_, Rgb565>,
    badge_text_style: MonoTextStyle<'_, Rgb565>,
    time_style: MonoTextStyle<'_, Rgb565>,
    line_colors: &[LineColor<'_>],
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    let x = column as i32 * 160 + 5;
    let y = 47 + row as i32 * 43;

    let fill = badge_color(&departure.line, line_colors);
    draw_badge(display, x, y - 15, &departure.line, fill, badge_text_style)?;
    Text::new(&departure.minutes, Point::new(x + 42, y), text_style).draw(display)?;
    Text::new(&departure.time, Point::new(x + 88, y - 2), time_style).draw(display)?;
    Text::new(&departure.destination, Point::new(x, y + 17), dim_text_style).draw(display)?;

    Ok(())
}

fn draw_badge<D>(
    display: &mut D,
    x: i32,
    y: i32,
    line: &str,
    badge_fill: Rgb565,
    badge_text_style: MonoTextStyle<'_, Rgb565>,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    Rectangle::new(Point::new(x, y), Size::new(34, 20))
        .into_styled(PrimitiveStyle::with_fill(badge_fill))
        .draw(display)?;
    Text::new(line, Point::new(x + 5, y + 15), badge_text_style).draw(display)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Theme {
    background: Rgb565,
    foreground: Rgb565,
    dim: Rgb565,
    grid: Rgb565,
    badge_text: Rgb565,
}

fn theme_for(name: Option<&str>) -> Theme {
    match name {
        Some("dark") => Theme {
            background: Rgb565::BLACK,
            foreground: Rgb565::WHITE,
            dim: Rgb565::CSS_GRAY,
            grid: Rgb565::CSS_DARK_GRAY,
            badge_text: Rgb565::BLACK,
        },
        // "light" or anything else (including None) → light theme
        _ => Theme {
            background: Rgb565::WHITE,
            foreground: Rgb565::BLACK,
            dim: Rgb565::CSS_GRAY,
            grid: Rgb565::CSS_LIGHT_GRAY,
            badge_text: Rgb565::BLACK,
        },
    }
}

// ---------------------------------------------------------------------------
// Pastel palette & line badge colours
// ---------------------------------------------------------------------------

/// Named pastel colours (name, Rgb565).
/// Rgb565::new(r5, g6, b5) where r5 = r8>>3, g6 = g8>>2, b5 = b8>>3.
static PASTELS: [(&str, Rgb565); 17] = [
    ("green",    Rgb565::new(13, 48, 13)),  // #6DC36D
    ("yellow",   Rgb565::new(26, 48,  8)),  // #D4C040
    ("purple",   Rgb565::new(22, 32, 26)),  // #B080D0
    ("blue",     Rgb565::new(14, 42, 27)),  // #70A8D8
    ("pink",     Rgb565::new(27, 32, 21)),  // #D880A8
    ("orange",   Rgb565::new(28, 36, 10)),  // #E09050
    ("red",      Rgb565::new(27, 30, 15)),  // #D87878
    ("teal",     Rgb565::new(10, 46, 22)),  // #50B8B0
    ("mint",     Rgb565::new(12, 52, 21)),  // #60D0A8
    ("lavender", Rgb565::new(21, 34, 28)),  // #A888E0
    ("peach",    Rgb565::new(29, 42, 14)),  // #E8A870
    ("coral",    Rgb565::new(28, 34, 15)),  // #E08878
    ("lime",     Rgb565::new(20, 54, 12)),  // #A0D860
    ("sky",      Rgb565::new(13, 46, 29)),  // #68B8E8
    ("rose",     Rgb565::new(28, 32, 20)),  // #E080A0
    ("cream",    Rgb565::new(27, 50, 16)),  // #D8C880
    ("cyan",     Rgb565::new(12, 52, 27)),  // #60D0D8
];

fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parse a `#rrggbb` hex string into an Rgb565 colour.
fn parse_hex_color(spec: &str) -> Option<Rgb565> {
    let b = spec.as_bytes();
    if b.len() < 7 {
        return None;
    }
    let r = (hex_nibble(b[1])? << 4) | hex_nibble(b[2])?;
    let g = (hex_nibble(b[3])? << 4) | hex_nibble(b[4])?;
    let bl = (hex_nibble(b[5])? << 4) | hex_nibble(b[6])?;
    Some(Rgb565::new(r >> 3, g >> 2, bl >> 3))
}

/// Resolve a colour spec: either a palette name (case-insensitive) or `#rrggbb`.
fn resolve_color(spec: &str) -> Option<Rgb565> {
    if spec.starts_with('#') {
        parse_hex_color(spec)
    } else {
        PASTELS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(spec))
            .map(|(_, c)| *c)
    }
}

/// Stable hash for cycling unmapped lines through the pastel palette.
fn line_palette_index(line: &str) -> usize {
    line.bytes().fold(0usize, |acc, b| acc.wrapping_add(b as usize)) % PASTELS.len()
}

/// Return the badge fill colour for a line.
fn badge_color(line: &str, line_colors: &[LineColor<'_>]) -> Rgb565 {
    for entry in line_colors {
        if entry.line == line {
            if let Some(color) = resolve_color(entry.color) {
                return color;
            }
        }
    }
    PASTELS[line_palette_index(line)].1
}

fn draw_status<D>(
    display: &mut D,
    status_style: MonoTextStyle<'_, Rgb565>,
    background: Rgb565,
    status: &str,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    Rectangle::new(Point::new(0, 305), Size::new(480, 15))
        .into_styled(PrimitiveStyle::with_fill(background))
        .draw(display)?;
    Text::new(status, Point::new(4, 316), status_style).draw(display)?;

    Ok(())
}
