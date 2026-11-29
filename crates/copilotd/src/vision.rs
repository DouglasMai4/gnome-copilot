use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cactus::{DescribeOptions, Scene};
use serde::Serialize;

use crate::apps::normalize;

const TILE_WIDTH: u32 = 1120;
const TILE_HEIGHT: u32 = 1200;
const OVERLAP: u32 = 160;
const SEAM: f32 = 3.0;
const MIN_REGION: u32 = 48;
const MAX_REGIONS: usize = 6;
const MAX_SIDE: u32 = 16_384;
const MATCH_FLOOR: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Fast,
    Full,
}

pub struct Frame {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Element {
    pub id: u32,
    pub kind: &'static str,
    pub text: String,
    pub rect: [f32; 4],
    pub line: u32,
    pub score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Box2 {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
}

impl Box2 {
    fn from_scene(bbox: [u16; 4], tile: Tile) -> Self {
        let scale = |v: u16, size: u32| f32::from(v.min(1000)) / 1000.0 * size as f32;
        Self {
            x1: tile.x as f32 + scale(bbox[0], tile.width),
            y1: tile.y as f32 + scale(bbox[1], tile.height),
            x2: tile.x as f32 + scale(bbox[2], tile.width),
            y2: tile.y as f32 + scale(bbox[3], tile.height),
        }
    }

    fn area(&self) -> f32 {
        (self.x2 - self.x1).max(0.0) * (self.y2 - self.y1).max(0.0)
    }

    fn height(&self) -> f32 {
        (self.y2 - self.y1).max(0.0)
    }

    fn center(&self) -> (f32, f32) {
        ((self.x1 + self.x2) / 2.0, (self.y1 + self.y2) / 2.0)
    }

    fn contains(&self, (x, y): (f32, f32)) -> bool {
        (self.x1..=self.x2).contains(&x) && (self.y1..=self.y2).contains(&y)
    }

    fn overlap(&self, other: &Self) -> f32 {
        let w = (self.x2.min(other.x2) - self.x1.max(other.x1)).max(0.0);
        let h = (self.y2.min(other.y2) - self.y1.max(other.y1)).max(0.0);
        let smaller = self.area().min(other.area());
        if smaller <= 0.0 { 0.0 } else { w * h / smaller }
    }

    fn vertical_overlap(&self, other: &Self) -> f32 {
        let h = (self.y2.min(other.y2) - self.y1.max(other.y1)).max(0.0);
        let smaller = self.height().min(other.height());
        if smaller <= 0.0 { 0.0 } else { h / smaller }
    }
}

struct Found {
    text: String,
    bbox: Box2,
    score: f32,
    button: bool,
}

pub fn capture_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir)
        .join("gnome-copilot")
}

pub fn options(detail: Detail) -> DescribeOptions {
    DescribeOptions {
        sections: vec!["objects", "text"],
        fields: vec!["bbox", "score"],
        max_objects: Some(64),
        max_text_lines: Some(if detail == Detail::Full { 96 } else { 64 }),
    }
}

impl Frame {
    pub fn load(path: &Path) -> Result<Self> {
        let dir = capture_dir();
        let real = path
            .canonicalize()
            .context("a captura de tela não foi encontrada")?;
        if !real.starts_with(dir.canonicalize().unwrap_or(dir)) {
            bail!("a captura precisa estar na pasta temporária do Copilot");
        }
        let file = std::fs::File::open(&real)?;
        Self::decode(std::io::BufReader::new(file))
    }

    fn decode(source: impl std::io::BufRead + std::io::Seek) -> Result<Self> {
        let mut decoder = png::Decoder::new(source);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().context("captura de tela ilegível")?;
        let mut buffer = vec![
            0;
            reader
                .output_buffer_size()
                .context("captura grande demais")?
        ];
        let info = reader
            .next_frame(&mut buffer)
            .context("captura de tela ilegível")?;
        let (width, height) = (info.width, info.height);
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            bail!("captura de tela com tamanho inválido");
        }
        let pixels = &buffer[..info.buffer_size()];
        let rgb = match info.color_type {
            png::ColorType::Rgb => pixels.to_vec(),
            png::ColorType::Rgba => pixels
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|[r, g, b, _]| [*r, *g, *b])
                .collect(),
            png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g]).collect(),
            png::ColorType::GrayscaleAlpha => pixels
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|[g, _]| [*g, *g, *g])
                .collect(),
            png::ColorType::Indexed => bail!("formato de captura não suportado"),
        };
        Ok(Self { rgb, width, height })
    }

    pub fn whole(&self) -> Tile {
        Tile {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }

    pub fn crop(&self, tile: Tile) -> Vec<u8> {
        let row = self.width as usize * 3;
        let (x, w) = (tile.x as usize * 3, tile.width as usize * 3);
        (tile.y..tile.y + tile.height)
            .flat_map(|y| {
                let start = y as usize * row + x;
                self.rgb[start..start + w].iter().copied()
            })
            .collect()
    }

    pub fn region(&self, [x, y, w, h]: [f64; 4]) -> Option<Tile> {
        let (fw, fh) = (f64::from(self.width), f64::from(self.height));
        let x1 = (x.clamp(0.0, 1.0) * fw).round() as u32;
        let y1 = (y.clamp(0.0, 1.0) * fh).round() as u32;
        let x2 = ((x + w).clamp(0.0, 1.0) * fw).round() as u32;
        let y2 = ((y + h).clamp(0.0, 1.0) * fh).round() as u32;
        (x2 >= x1 + MIN_REGION && y2 >= y1 + MIN_REGION).then_some(Tile {
            x: x1,
            y: y1,
            width: x2 - x1,
            height: y2 - y1,
        })
    }

    pub fn tiles(&self, detail: Detail, regions: &[Tile]) -> Vec<Tile> {
        let mut tiles = vec![self.whole()];
        if detail == Detail::Fast {
            return tiles;
        }
        let whole = [self.whole()];
        let regions = if regions.is_empty() {
            &whole[..]
        } else {
            regions
        };
        for region in regions.iter().take(MAX_REGIONS) {
            for tile in region.split() {
                if !tiles.contains(&tile) {
                    tiles.push(tile);
                }
            }
        }
        tiles
    }
}

impl Tile {
    fn split(&self) -> Vec<Tile> {
        let axis = |size: u32, tile: u32| -> Vec<(u32, u32)> {
            if size <= tile + OVERLAP {
                return vec![(0, size)];
            }
            let count = (size - OVERLAP).div_ceil(tile - OVERLAP);
            let span = (size + OVERLAP * (count - 1)).div_ceil(count);
            (0..count)
                .map(|i| ((i * (span - OVERLAP)).min(size - span), span))
                .collect()
        };
        let mut tiles = Vec::new();
        for (y, height) in axis(self.height, TILE_HEIGHT) {
            for &(x, width) in &axis(self.width, TILE_WIDTH) {
                tiles.push(Tile {
                    x: self.x + x,
                    y: self.y + y,
                    width,
                    height,
                });
            }
        }
        tiles
    }

    fn cuts(&self, bbox: &Box2, width: u32, height: u32) -> bool {
        let (x1, y1) = (self.x as f32, self.y as f32);
        let (x2, y2) = (x1 + self.width as f32, y1 + self.height as f32);
        (self.x > 0 && bbox.x1 - x1 < SEAM)
            || (self.y > 0 && bbox.y1 - y1 < SEAM)
            || (self.x + self.width < width && x2 - bbox.x2 < SEAM)
            || (self.y + self.height < height && y2 - bbox.y2 < SEAM)
    }
}

fn collect(scenes: &[(Tile, Scene)], width: u32, height: u32) -> Vec<Found> {
    let mut ordered: Vec<&(Tile, Scene)> = scenes.iter().collect();
    ordered.sort_by_key(|(tile, _)| u64::from(tile.width) * u64::from(tile.height));
    let mut found: Vec<Found> = Vec::new();
    for (tile, scene) in ordered {
        let buttons: Vec<Box2> = scene
            .objects
            .iter()
            .filter(|o| o.name.contains("button"))
            .map(|o| Box2::from_scene(o.bbox, *tile))
            .collect();
        for line in &scene.text {
            let text = line.string.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                continue;
            }
            let bbox = Box2::from_scene(line.bbox, *tile);
            if tile.cuts(&bbox, width, height) {
                continue;
            }
            let candidate = Found {
                button: buttons.iter().any(|b| b.contains(bbox.center())),
                text,
                bbox,
                score: line.score,
            };
            match found.iter_mut().find(|f| f.bbox.overlap(&bbox) > 0.6) {
                Some(existing) => existing.button |= candidate.button,
                None => found.push(candidate),
            }
        }
    }
    found
}

pub fn elements(scenes: &[(Tile, Scene)], width: u32, height: u32) -> Vec<Element> {
    let mut found = collect(scenes, width, height);
    found.sort_by(|a, b| a.bbox.center().1.total_cmp(&b.bbox.center().1));

    let mut lines: Vec<Vec<Found>> = Vec::new();
    for f in found {
        match lines.last_mut() {
            Some(line) if line[0].bbox.vertical_overlap(&f.bbox) >= 0.5 => line.push(f),
            _ => lines.push(vec![f]),
        }
    }

    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    let mut out = Vec::new();
    for (index, mut line) in lines.into_iter().enumerate() {
        line.sort_by(|a, b| a.bbox.x1.total_cmp(&b.bbox.x1));
        for f in line {
            out.push(Element {
                id: out.len() as u32 + 1,
                kind: if f.button { "button" } else { "text" },
                text: f.text,
                rect: [
                    (f.bbox.x1 / w).clamp(0.0, 1.0),
                    (f.bbox.y1 / h).clamp(0.0, 1.0),
                    ((f.bbox.x2 - f.bbox.x1) / w).clamp(0.0, 1.0),
                    ((f.bbox.y2 - f.bbox.y1) / h).clamp(0.0, 1.0),
                ],
                line: index as u32,
                score: f.score,
            });
        }
    }
    out
}

fn words(text: &str) -> Vec<String> {
    normalize(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let current = row[j + 1];
            row[j + 1] = (previous + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(current + 1);
            previous = current;
        }
    }
    row[b.len()]
}

fn closeness(a: &str, b: &str) -> f32 {
    let longest = a.chars().count().max(b.chars().count());
    if longest == 0 {
        return 0.0;
    }
    1.0 - distance(a, b) as f32 / longest as f32
}

fn same_word(a: &str, b: &str) -> bool {
    a == b || (a.chars().count() >= 4 && closeness(a, b) >= 0.75)
}

fn similarity(query: &[String], text: &[String]) -> f32 {
    if query.is_empty() || text.is_empty() {
        return 0.0;
    }
    if query == text {
        return 1.0;
    }
    let (q, t) = (query.concat(), text.concat());
    let whole = closeness(&q, &t);
    if whole >= 0.8 {
        return 0.9 * whole;
    }
    if t.starts_with(&q) || q.starts_with(&t) {
        return 0.85;
    }
    let hits = query
        .iter()
        .filter(|w| {
            text.iter()
                .any(|t| same_word(w, t) || (w.len() >= 4 && t.starts_with(w.as_str())))
        })
        .count();
    let coverage = hits as f32 / query.len() as f32;
    let precision = hits as f32 / text.len() as f32;
    0.8 * coverage * (0.5 + 0.5 * precision)
}

pub fn find<'a>(elements: &'a [Element], query: &str) -> Option<&'a Element> {
    let query = words(query);
    elements
        .iter()
        .map(|e| {
            let bonus = if e.kind == "button" { 0.05 } else { 0.0 };
            (e, similarity(&query, &words(&e.text)) + bonus)
        })
        .filter(|(_, score)| *score >= MATCH_FLOOR)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(e, _)| e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cactus::{Detection, TextLine};

    fn text(string: &str, bbox: [u16; 4]) -> TextLine {
        TextLine {
            string: string.into(),
            bbox,
            score: 0.8,
        }
    }

    fn settings_scene() -> Scene {
        Scene {
            objects: vec![Detection {
                id: 3,
                name: "button".into(),
                bbox: [883, 916, 938, 947],
                score: 0.6,
            }],
            text: vec![
                text("Adicionar usuario", [792, 17, 947, 53]),
                text("Usuarios", [13, 17, 90, 56]),
                text("Douglas Maia", [44, 146, 162, 191]),
                text("Login automático", [46, 325, 190, 365]),
                text("Salvar", [881, 909, 939, 954]),
            ],
        }
    }

    fn frame(width: u32, height: u32) -> Frame {
        Frame {
            rgb: vec![0; (width * height * 3) as usize],
            width,
            height,
        }
    }

    #[test]
    fn small_frames_are_one_tile() {
        let f = frame(800, 600);
        assert_eq!(f.tiles(Detail::Full, &[]), vec![f.whole()]);
        assert_eq!(f.tiles(Detail::Fast, &[]), vec![f.whole()]);
    }

    #[test]
    fn tiles_cover_the_frame_with_overlap() {
        let f = frame(1920, 1080);
        let tiles = f.tiles(Detail::Full, &[]);
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0], f.whole());
        let tiles = &tiles[1..];
        assert!(tiles.iter().all(|t| t.height == 1080));
        for t in tiles {
            assert!(t.x + t.width <= 1920 && t.y + t.height <= 1080);
            assert!(t.width <= TILE_WIDTH + OVERLAP && t.height <= TILE_HEIGHT + OVERLAP);
        }
        assert_eq!(tiles.iter().map(|t| t.x + t.width).max(), Some(1920));
        assert_eq!(tiles.iter().map(|t| t.y + t.height).max(), Some(1080));
        assert!(tiles[1].x < tiles[0].x + tiles[0].width);
        assert_eq!(
            f.crop(tiles[1]).len(),
            (tiles[1].width * tiles[1].height * 3) as usize
        );
        assert_eq!(frame(1000, 3000).tiles(Detail::Full, &[]).len(), 4);
    }

    #[test]
    fn windows_become_tiles() {
        let f = frame(1440, 900);
        let dialog = f.region([0.38, 0.39, 0.24, 0.26]).unwrap();
        assert_eq!(
            (dialog.x, dialog.y, dialog.width, dialog.height),
            (547, 351, 346, 234)
        );
        assert_eq!(f.tiles(Detail::Full, &[dialog]), vec![f.whole(), dialog]);
        assert_eq!(f.tiles(Detail::Fast, &[dialog]), vec![f.whole()]);
        assert!(f.region([0.5, 0.5, 0.01, 0.01]).is_none());
        let wide = f.region([-0.2, 0.0, 1.5, 1.0]).unwrap();
        assert_eq!(wide, f.whole());
        assert_eq!(f.tiles(Detail::Full, &[wide]).len(), 3);
    }

    #[test]
    fn window_crops_win_over_the_whole_frame() {
        let whole = Tile {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        };
        let dialog = Tile {
            x: 400,
            y: 250,
            width: 640,
            height: 400,
        };
        let scenes = [
            (
                whole,
                Scene {
                    objects: vec![],
                    text: vec![
                        text("Dedde de1.coploEadD8374G75", [414, 490, 600, 520]),
                        text("Fechar", [426, 583, 463, 600]),
                    ],
                },
            ),
            (
                dialog,
                Scene {
                    objects: vec![],
                    text: vec![
                        text("Pedido 4821 confirmado", [328, 490, 718, 530]),
                        text("Codigo de rastreio: BR928374615", [334, 540, 712, 580]),
                    ],
                },
            ),
        ];
        let texts: Vec<String> = elements(&scenes, 1440, 900)
            .into_iter()
            .map(|e| e.text)
            .collect();
        assert_eq!(
            texts,
            [
                "Pedido 4821 confirmado",
                "Codigo de rastreio: BR928374615",
                "Fechar"
            ]
        );
    }

    #[test]
    fn tall_icons_do_not_merge_lines() {
        let f = frame(1000, 1000);
        let scene = Scene {
            objects: vec![],
            text: vec![
                text("Pedido 4821", [100, 440, 300, 460]),
                text("?", [50, 440, 90, 482]),
                text("Codigo", [100, 465, 300, 482]),
            ],
        };
        let els = elements(&[(f.whole(), scene)], 1000, 1000);
        let line = |t: &str| els.iter().find(|e| e.text == t).unwrap().line;
        assert_eq!(line("?"), line("Pedido 4821"));
        assert_ne!(line("Codigo"), line("Pedido 4821"));
    }

    #[test]
    fn strips_drop_lines_cut_by_a_seam() {
        let whole = Tile {
            x: 0,
            y: 0,
            width: 1400,
            height: 500,
        };
        let left = Tile {
            width: 780,
            ..whole
        };
        let scenes = [
            (
                whole,
                Scene {
                    objects: vec![],
                    text: vec![text("Pedido 4821 confirmado", [400, 100, 600, 140])],
                },
            ),
            (
                left,
                Scene {
                    objects: vec![],
                    text: vec![text("Pedido 48", [718, 100, 1000, 140])],
                },
            ),
        ];
        let els = elements(&scenes, 1400, 500);
        assert_eq!(els.len(), 1);
        assert_eq!(els[0].text, "Pedido 4821 confirmado");
    }

    #[test]
    fn crops_rows() {
        let f = Frame {
            rgb: (0..4 * 2 * 3).map(|v| v as u8).collect(),
            width: 4,
            height: 2,
        };
        let crop = f.crop(Tile {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        });
        assert_eq!(crop, [15, 16, 17, 18, 19, 20]);
    }

    #[test]
    fn elements_follow_reading_order() {
        let f = frame(1280, 800);
        let els = elements(&[(f.whole(), settings_scene())], 1280, 800);
        let order: Vec<&str> = els.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            order,
            [
                "Usuarios",
                "Adicionar usuario",
                "Douglas Maia",
                "Login automático",
                "Salvar"
            ]
        );
        assert_eq!(els[0].line, els[1].line);
        assert_ne!(els[1].line, els[2].line);
        assert_eq!(els[4].kind, "button");
        assert_eq!(els[0].kind, "text");
        assert!((els[4].rect[0] - 0.881).abs() < 1e-3);
    }

    #[test]
    fn tiles_merge_duplicates_and_map_back() {
        let left = Tile {
            x: 0,
            y: 0,
            width: 1000,
            height: 500,
        };
        let right = Tile {
            x: 900,
            y: 0,
            width: 1000,
            height: 500,
        };
        let scenes = [
            (
                left,
                Scene {
                    objects: vec![],
                    text: vec![text("Blueto", [920, 100, 1000, 140])],
                },
            ),
            (
                right,
                Scene {
                    objects: vec![],
                    text: vec![
                        text("Bluetooth", [20, 100, 110, 140]),
                        text("Wi-Fi", [500, 400, 560, 440]),
                    ],
                },
            ),
        ];
        let els = elements(&scenes, 1900, 500);
        assert_eq!(els.len(), 2);
        assert_eq!(els[0].text, "Bluetooth");
        assert!((els[1].rect[0] - 1400.0 / 1900.0).abs() < 1e-3);
    }

    #[test]
    fn finds_targets_by_label() {
        let f = frame(1280, 800);
        let els = elements(&[(f.whole(), settings_scene())], 1280, 800);
        let hit = |q: &str| find(&els, q).map(|e| e.text.as_str());
        assert_eq!(hit("Adicionar usuário"), Some("Adicionar usuario"));
        assert_eq!(hit("salvar"), Some("Salvar"));
        assert_eq!(hit("login"), Some("Login automático"));
        assert_eq!(hit("adicionar"), Some("Adicionar usuario"));
        assert_eq!(hit("excluir conta"), None);
        assert_eq!(hit("usuários"), Some("Usuarios"));
        assert_eq!(hit(""), None);
    }

    #[test]
    fn tolerates_ocr_mistakes() {
        let els = [Element {
            id: 1,
            kind: "button",
            text: "Adicionar us urio".into(),
            rect: [0.0; 4],
            line: 0,
            score: 0.7,
        }];
        assert!(find(&els, "Adicionar usuário").is_some());
        assert!(find(&els, "Remover").is_none());
        assert_eq!(distance("kitten", "sitting"), 3);
    }

    #[test]
    fn decodes_rgba_png() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[1, 2, 3, 255, 4, 5, 6, 0])
                .unwrap();
        }
        let f = Frame::decode(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!((f.width, f.height), (2, 1));
        assert_eq!(f.rgb, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn live_locate() {
        let (Ok(lib), Ok(weights), Ok(png)) = (
            std::env::var("CACTUS_LIB"),
            std::env::var("MIRAGE_WEIGHTS"),
            std::env::var("MIRAGE_PNG"),
        ) else {
            return;
        };
        let file = std::fs::File::open(png).unwrap();
        let frame = Frame::decode(std::io::BufReader::new(file)).unwrap();
        let mut agent = crate::agent::Agent::default();
        for detail in [Detail::Fast, Detail::Full] {
            let started = std::time::Instant::now();
            let scenes = agent
                .describe(lib.as_ref(), weights.as_ref(), 0, &frame, detail, &[])
                .unwrap();
            let els = elements(&scenes, frame.width, frame.height);
            println!(
                "{detail:?}: {} elements in {:?}",
                els.len(),
                started.elapsed()
            );
            for e in &els {
                println!(
                    "  {:>2} L{:<2} {:<6} {:?} {}",
                    e.id, e.line, e.kind, e.rect, e.text
                );
            }
            let save = find(&els, "salvar").expect("finds Salvar");
            assert!((save.rect[0] + save.rect[2] / 2.0 - 1172.0 / 1280.0).abs() < 0.03);
            assert!(find(&els, "Adicionar usuário").is_some());
        }
    }

    #[test]
    fn refuses_paths_outside_the_capture_dir() {
        assert!(Frame::load(Path::new("/etc/hostname")).is_err());
    }
}
