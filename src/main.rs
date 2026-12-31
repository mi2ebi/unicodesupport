#![allow(
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "annoying"
)]

use std::{
    collections::{HashMap, HashSet},
    fs,
    process::Command,
    sync::LazyLock,
    thread,
    time::{Duration, Instant},
};

use rayon::prelude::*;
use reqwest::blocking::Client;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone)]
struct Block {
    name: String,
    start: u32,
    end: u32,
}
#[derive(Debug, Clone)]
struct Script {
    name: String,
    alias: String,
    start: u32,
    end: u32,
}

#[derive(Debug)]
struct UnicodeStatus {
    assigned: Vec<bool>,          // not Cn
    coverage_eligible: Vec<bool>, // not Cn or Co or Cs
}
impl UnicodeStatus {
    fn new() -> Self {
        const CODEPOINT_COUNT: usize = 0x11_0000;
        Self {
            assigned: vec![false; CODEPOINT_COUNT],
            coverage_eligible: vec![false; CODEPOINT_COUNT],
        }
    }

    fn set_range(&mut self, start: u32, end: u32, category: &str) {
        let start = start as usize;
        let end = end as usize;
        self.assigned[start ..= end].fill(category != "Cn");
        self.coverage_eligible[start ..= end].fill(!matches!(category, "Cn" | "Co" | "Cs"));
    }
}

fn try_fetch(url: &str) -> Option<String> {
    static CLIENT: LazyLock<Client> =
        LazyLock::new(|| Client::builder().timeout(Duration::from_mins(1)).build().unwrap());
    const RETRY_MAX: i32 = 3;
    for attempt in 0 .. RETRY_MAX {
        match CLIENT.get(url).send() {
            Ok(resp) => {
                let text = resp.text();
                match text {
                    Ok(text) => {
                        fs::write(url.split('/').next_back().unwrap(), &text).unwrap();
                        return Some(text);
                    }
                    Err(e) if attempt < RETRY_MAX - 1 => {
                        println!("retry {}/{RETRY_MAX} for {url}: {e}", attempt + 1);
                        thread::sleep(Duration::from_secs(1));
                    }
                    Err(_) => return None,
                }
            }
            Err(e) if attempt < RETRY_MAX - 1 => {
                println!("retry {}/{RETRY_MAX} for {url}: {e}", attempt + 1);
                thread::sleep(Duration::from_secs(1));
            }
            Err(_) => return None,
        }
    }
    unreachable!()
}

fn fetch_latest_ucd(f: &str) -> String {
    let mut response = try_fetch(&format!("https://www.unicode.org/Public/draft/ucd/{f}.txt"));
    if response.clone().is_none_or(|r| r.starts_with('<')) {
        response = try_fetch(&format!("https://www.unicode.org/Public/latest/ucd/{f}.txt"));
    }
    let Some(response) = response else {
        panic!("ohno");
    };
    response
}

fn fetch_blocks() -> Vec<Block> {
    let response = fetch_latest_ucd("Blocks");
    response
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let parts = line.split(';').collect::<Vec<_>>();
            let range = parts[0].trim().split("..").collect::<Vec<_>>();
            let start = u32::from_str_radix(range[0], 16).unwrap();
            let end = u32::from_str_radix(range[1], 16).unwrap();
            Block { name: parts[1].trim().to_string(), start, end }
        })
        .collect()
}

fn fetch_scripts() -> Vec<Script> {
    let response = fetch_latest_ucd("Scripts");
    let aliases = fetch_script_aliases();
    response
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.split('#').next().unwrap().trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            let parts = line.split(';').collect::<Vec<_>>();
            let range = parts[0].trim().split("..").collect::<Vec<_>>();
            let name = parts[1].trim().to_string();
            let alias = aliases.get(&name).cloned().unwrap_or_default();
            let start = u32::from_str_radix(range[0], 16).unwrap();
            let end =
                if range.len() == 2 { u32::from_str_radix(range[1], 16).unwrap() } else { start };
            Script { name, alias, start, end }
        })
        .collect()
}

fn fetch_script_aliases() -> HashMap<String, String> {
    let response = fetch_latest_ucd("PropertyValueAliases");
    response
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .filter_map(|line| {
            let parts = line.split('#').next()?.split(';').map(str::trim).collect::<Vec<_>>();
            if parts.len() < 3 || parts[0] != "sc" {
                return None;
            }
            Some((parts[2].to_string(), parts[1].to_string()))
        })
        .collect()
}

fn fetch_unicode_status() -> UnicodeStatus {
    let response = fetch_latest_ucd("UnicodeData");
    let mut status = UnicodeStatus::new();
    // (start, range name, general category)
    let mut range_start: Option<(u32, String, String)> = None;
    for line in response.lines().filter(|line| !line.trim().is_empty()) {
        let fields = line.split(';').collect::<Vec<_>>();
        let cp = u32::from_str_radix(fields[0], 16).unwrap();
        let name = fields[1];
        let category = fields[2];
        if let Some(name) = name.strip_suffix(", First>") {
            assert!(
                range_start.replace((cp, name.to_owned(), category.to_owned())).is_none(),
                "nested unicodedata ranges"
            );
        } else if let Some(name) = name.strip_suffix(", Last>") {
            let (start, first_name, first_category) =
                range_start.take().expect("unicodedata Last without First");
            assert_eq!(first_name, name, "mismatched unicodedata range");
            assert_eq!(first_category, category, "mismatched unicodedata categories");
            assert!(start <= cp, "invalid unicodedata range");
            status.set_range(start, cp, category);
        } else {
            assert!(range_start.is_none(), "ordinary unicodedata entry inside a First/Last range");
            status.set_range(cp, cp, category);
        }
    }
    assert!(range_start.is_none(), "unclosed unicodedata range");
    status
}

fn build_codepoint_map() -> (HashMap<u32, Vec<String>>, HashSet<String>, HashSet<String>) {
    println!("building font map from fc-list...");
    let output = Command::new("fc-list")
        .args([":", "-f", "%{family[0]}\t%{charset}\t%{slant}\n"])
        .output()
        .unwrap();
    let mut map: HashMap<u32, HashSet<String>> = HashMap::new();
    let mut italic_families: HashSet<String> = HashSet::new();
    let mut families: HashSet<String> = HashSet::new();
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let mut fields = line.splitn(3, '\t');
        let (Some(base_family), Some(charset_part), Some(slant_part)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let base_family = base_family.trim().to_string();
        if base_family.is_empty() {
            continue;
        }
        families.insert(base_family.clone());
        let slant: i32 = slant_part.trim().parse().unwrap_or(0);
        if slant >= 100 {
            italic_families.insert(base_family.clone());
        }
        for range in charset_part.split_whitespace() {
            if let Some((start, end)) = range.split_once('-') {
                let start_cp = u32::from_str_radix(start, 16).unwrap();
                let end_cp = u32::from_str_radix(end, 16).unwrap();
                for cp in start_cp ..= end_cp {
                    map.entry(cp).or_default().insert(base_family.clone());
                }
            } else {
                let cp = u32::from_str_radix(range, 16).unwrap();
                map.entry(cp).or_default().insert(base_family.clone());
            }
        }
    }
    let map = map
        .into_iter()
        .map(|(cp, families)| {
            let mut families = families.into_iter().collect::<Vec<_>>();
            families.sort();
            (cp, families)
        })
        .collect();
    (map, italic_families, families)
}

fn codepoint_ranges_json(cps: Vec<u32>) -> Vec<Value> {
    if cps.is_empty() {
        return vec![];
    }
    to_ranges(cps)
        .into_iter()
        .map(|(start, end)| {
            if start == end {
                json!(format!("{start:04x}"))
            } else {
                json!([format!("{start:04x}"), format!("{end:04x}")])
            }
        })
        .collect()
}

fn process_block(
    block: &Block,
    font_map: &HashMap<u32, Vec<String>>,
    status: &UnicodeStatus,
) -> Value {
    let start_hex = format!("{:04x}", block.start);
    let end_hex = format!("{:04x}", block.end);
    let mut coverage_total = 0;
    let mut unassigned = Vec::new();
    for cp in block.start ..= block.end {
        let index = cp as usize;
        if !status.assigned[index] {
            unassigned.push(cp);
        }
        if status.coverage_eligible[index] {
            coverage_total += 1;
        }
    }
    let chars = (block.start ..= block.end)
        .filter_map(|codepoint| {
            let families = font_map.get(&codepoint)?;
            Some((format!("{codepoint:04x}"), json!(families)))
        })
        .collect::<Map<String, Value>>();
    json!({
        "name": block.name,
        "start": start_hex,
        "end": end_hex,
        "coverage_total": coverage_total,
        "unassigned": codepoint_ranges_json(unassigned),
        "chars": chars,
        "characters": codepoint_ranges_json(
            (block.start ..= block.end)
                .filter(|cp| status.coverage_eligible[*cp as usize])
                .collect(),
        ),
    })
}

fn invert_map(cp_map: &HashMap<u32, Vec<String>>) -> HashMap<String, Vec<u32>> {
    let mut font_map: HashMap<String, Vec<u32>> = HashMap::new();
    #[allow(clippy::iter_over_hash_type, reason = "making another hashmap")]
    for (&cp, families) in cp_map {
        for family in families {
            font_map.entry(family.clone()).or_default().push(cp);
        }
    }
    font_map
}

fn to_ranges(mut cps: Vec<u32>) -> Vec<(u32, u32)> {
    cps.sort_unstable();
    let mut ranges = Vec::new();
    let mut start = cps[0];
    let mut prev = cps[0];
    for &cp in &cps[1 ..] {
        if cp != prev + 1 {
            ranges.push((start, prev));
            start = cp;
        }
        prev = cp;
    }
    ranges.push((start, prev));
    ranges
}

fn font_ranges_to_json(
    map: &HashMap<String, Vec<(u32, u32)>>,
    italic_families: &HashSet<String>,
) -> Value {
    let mut fonts = map.iter().collect::<Vec<_>>();
    fonts.sort_by_key(|(a, _)| a.to_lowercase());
    let fonts = fonts
        .into_iter()
        .map(|(font, ranges)| {
            let ranges_json = ranges
                .iter()
                .map(|(start, end)| {
                    if start == end {
                        json!(format!("{start:04x}"))
                    } else {
                        json!([format!("{start:04x}"), format!("{end:04x}")])
                    }
                })
                .collect::<Vec<_>>();
            json!({
                "font": font,
                "italic": italic_families.contains(font),
                "ranges": ranges_json
            })
        })
        .collect::<Vec<_>>();
    json!(fonts)
}

fn font_names_txt(families: &HashSet<String>) -> String {
    let mut names = families.iter().collect::<Vec<_>>();
    names.sort_by_key(|name| name.to_lowercase());
    names.iter().map(|name| name.as_str()).collect::<Vec<_>>().join("\n") + "\n"
}

fn build_script_totals(scripts: &[Script], status: &UnicodeStatus) -> HashMap<String, usize> {
    let mut totals = HashMap::new();
    for script in scripts {
        let count = (script.start ..= script.end)
            .filter(|cp| status.coverage_eligible[*cp as usize])
            .count();
        *totals.entry(script.name.clone()).or_default() += count;
    }
    totals
}

fn build_script_data(scripts: &[Script], status: &UnicodeStatus) -> Value {
    let mut data: HashMap<String, (String, Vec<Value>, Vec<u32>)> = HashMap::new();
    for script in scripts {
        let entry = data
            .entry(script.name.clone())
            .or_insert_with(|| (script.alias.clone(), Vec::new(), Vec::new()));
        let range = if script.start == script.end {
            json!(format!("{:04x}", script.start))
        } else {
            json!([format!("{:04x}", script.start), format!("{:04x}", script.end)])
        };
        entry.1.push(range);
        entry.2.extend(
            (script.start ..= script.end).filter(|cp| status.coverage_eligible[*cp as usize]),
        );
    }
    let mut data = data.into_iter().collect::<Vec<_>>();
    data.sort_by(|(a, _), (b, _)| a.cmp(b));
    json!(
        data.into_iter()
            .map(|(name, (alias, ranges, characters))| {
                json!({
                    "name": name,
                    "alias": alias,
                    "ranges": ranges,
                    "characters": codepoint_ranges_json(characters)
                })
            })
            .collect::<Vec<_>>()
    )
}

fn build_font_script_coverage(
    scripts: &[Script],
    cp_map: &HashMap<u32, Vec<String>>,
    status: &UnicodeStatus,
) -> Value {
    let script_totals = build_script_totals(scripts, status);
    let mut per_font: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for script in scripts {
        for cp in script.start ..= script.end {
            if !status.coverage_eligible[cp as usize] {
                continue;
            }
            let Some(fonts) = cp_map.get(&cp) else {
                continue;
            };
            for font in fonts {
                *per_font
                    .entry(font.clone())
                    .or_default()
                    .entry(script.name.clone())
                    .or_default() += 1;
            }
        }
    }
    let mut fonts = per_font.into_iter().collect::<Vec<_>>();
    fonts.sort_by_key(|(name, _)| name.to_lowercase());
    json!(
        fonts
            .into_iter()
            .map(|(font, counts)| {
                let mut scripts_json = Map::new();
                let mut scripts_sorted = counts.into_iter().collect::<Vec<_>>();
                scripts_sorted.sort_by_key(|(name, _)| name.clone());
                for (script, supported) in scripts_sorted {
                    let total = script_totals[&script];
                    if supported == 0 || total == 0 {
                        continue;
                    }
                    let pct = supported as f64 / total as f64 * 100.;
                    scripts_json.insert(script, json!(pct));
                }
                json!({
                    "font": font,
                    "scripts": scripts_json
                })
            })
            .collect::<Vec<_>>()
    )
}

fn main() {
    let start_time = Instant::now();
    let (cp_map, italic_families, families) = build_codepoint_map();
    println!("codepoint map built");
    let mut blocks = fetch_blocks();
    blocks.sort_by_key(|block| block.start);
    let scripts = fetch_scripts();
    // let extensions = fetch_script_extensions();
    let unicode_status = fetch_unicode_status();
    println!("got all unicode files");
    // let script_fonts = build_script_fonts(&families, &scripts,
    // &unicode_status);
    println!(
        "there are {} blocks and {} scripts",
        blocks.len(),
        scripts.iter().map(|s| &s.name).collect::<HashSet<_>>().len()
    );
    let data = blocks
        .par_iter()
        .map(|block| process_block(block, &cp_map, &unicode_status))
        .collect::<Vec<_>>();
    let bjson = serde_json::to_string_pretty(&data).unwrap() + "\n";
    fs::write("blocks.json", &bjson).unwrap();
    let bjson_min = serde_json::to_string(&data).unwrap() + "\n";
    fs::write("blocks.min.json", &bjson_min).unwrap();
    let font_ranges = invert_map(&cp_map)
        .into_iter()
        .map(|(font, cps)| {
            let ranges = to_ranges(cps);
            (font, ranges)
        })
        .collect();
    println!("map inverted");
    let fjson = serde_json::to_string_pretty(&font_ranges_to_json(&font_ranges, &italic_families))
        .unwrap()
        + "\n";
    fs::write("fonts.json", &fjson).unwrap();
    let names = font_names_txt(&families);
    fs::write("font-names.txt", &names).unwrap();
    let sjson = serde_json::to_string_pretty(&build_font_script_coverage(
        &scripts,
        &cp_map,
        &unicode_status,
    ))
    .unwrap()
        + "\n";
    fs::write("font-scripts.json", &sjson).unwrap();
    let script_data =
        serde_json::to_string_pretty(&build_script_data(&scripts, &unicode_status)).unwrap() + "\n";
    fs::write("scripts.json", &script_data).unwrap();
    let elapsed = start_time.elapsed();
    println!("finished in {elapsed:?}");
    println!(
        "blocks:  {:5.2} MiB pretty, {:5.2} MiB minified\nfonts:   {:5.2} MiB pretty\nscripts: \
         {:5.2} MiB pretty",
        to_mebi(bjson.len()),
        to_mebi(bjson_min.len()),
        to_mebi(fjson.len()),
        to_mebi(sjson.len()),
    );
}

fn to_mebi(bytes: usize) -> f64 { bytes as f64 / 1_048_576. }
