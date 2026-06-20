fn main() {
    export_local_secret("HOPON_WIFI_SSID");
    export_local_secret("HOPON_WIFI_PASSWORD");
    export_tracked_stops_json();

    linker_be_nice();
    // make sure linkall.x is the last linker script (otherwise might cause problems with flip-link)
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}

fn export_local_secret(key: &str) {
    println!("cargo:rerun-if-env-changed={key}");
    println!("cargo:rerun-if-changed=secrets.env");

    let value = std::env::var(key)
        .ok()
        .or_else(|| read_secret_from_file(key))
        .unwrap_or_default();

    println!("cargo:rustc-env={key}={value}");
}

fn read_secret_from_file(key: &str) -> Option<String> {
    let contents = std::fs::read_to_string("secrets.env").ok()?;

    contents.lines().find_map(|line| {
        let line = line.trim();

        if line.is_empty() || line.starts_with('#') {
            return None;
        }

        let (name, value) = line.split_once('=')?;

        if name.trim() == key {
            Some(value.trim().trim_matches('"').to_owned())
        } else {
            None
        }
    })
}

fn export_tracked_stops_json() {
    println!("cargo:rerun-if-env-changed=HOPON_TRACKED_STOPS_JSON");
    println!("cargo:rerun-if-changed=tracked_stops.json");
    println!("cargo:rerun-if-changed=tracked_stops.example.json");

    let json = std::env::var("HOPON_TRACKED_STOPS_JSON")
        .ok()
        .or_else(|| std::fs::read_to_string("tracked_stops.json").ok())
        .or_else(|| std::fs::read_to_string("tracked_stops.example.json").ok())
        .unwrap_or_else(|| "{\"trackedStops\":[],\"filter\":{\"mode\":\"all\",\"rules\":[]}}".to_owned());

    println!("cargo:rustc-env=HOPON_TRACKED_STOPS_JSON={}", one_line_json(&json));
}

fn one_line_json(json: &str) -> String {
    json.lines().map(str::trim).collect()
}

fn linker_be_nice() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let kind = &args[1];
        let what = &args[2];

        match kind.as_str() {
            "undefined-symbol" => match what.as_str() {
                what if what.starts_with("_defmt_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `defmt` not found - make sure `defmt.x` is added as a linker script and you have included `use defmt_rtt as _;`"
                    );
                    eprintln!();
                }
                "_stack_start" => {
                    eprintln!();
                    eprintln!("💡 Is the linker script `linkall.x` missing?");
                    eprintln!();
                }
                what if what.starts_with("esp_rtos_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `esp-radio` has no scheduler enabled. Make sure you have initialized `esp-rtos` or provided an external scheduler."
                    );
                    eprintln!();
                }
                "embedded_test_linker_file_not_added_to_rustflags" => {
                    eprintln!();
                    eprintln!(
                        "💡 `embedded-test` not found - make sure `embedded-test.x` is added as a linker script for tests"
                    );
                    eprintln!();
                }
                "free"
                | "malloc"
                | "calloc"
                | "get_free_internal_heap_size"
                | "malloc_internal"
                | "realloc_internal"
                | "calloc_internal"
                | "free_internal" => {
                    eprintln!();
                    eprintln!(
                        "💡 Did you forget the `esp-alloc` dependency or didn't enable the `compat` feature on it?"
                    );
                    eprintln!();
                }
                _ => (),
            },
            // we don't have anything helpful for "missing-lib" yet
            _ => {
                std::process::exit(1);
            }
        }

        std::process::exit(0);
    }

    println!(
        "cargo:rustc-link-arg=-Wl,--error-handling-script={}",
        std::env::current_exe().unwrap().display()
    );
}
