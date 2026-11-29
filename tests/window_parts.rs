//! The window's parts that need no compositor: the bitmap font, the picture, the keys and the mouse.
#![cfg(feature = "window")]

use std::path::Path;

use feet::config::Config;
use feet::draw::Model;
use feet::layout::{Axis, Dir, Node, Rect};
use feet::proto::{self, PaneView, Size, ToServer, View};
use feet::vt::grid::{self, Cell, Color, Row, Style, SPACER};
use feet::window::font::Font;
use feet::window::keys::{encode, shortcut, Shortcut};
use feet::window::mouse::{Act, Button, Mouse, Pointer, Selection};
use feet::window::paint::{paint, Picture};
use lazyui::input::{Key, Mods};

const MINI: &[u8] = include_bytes!("fixtures/mini.bdf");

/// The `A` of the font, as its rows of bits read in the file: top row first, six dots to a row.
const A: [&str; 13] = [
    "......", "......", "..#...", ".#.#..", "#...#.", "#...#.", "#...#.", "#####.", "#...#.", "#...#.", "#...#.",
    "......", "......",
];

fn font() -> Font {
    Font::from_bdf(MINI).unwrap()
}

fn dots(font: &mut Font, ch: char) -> Vec<String> {
    let width = font.width() as usize;
    let glyph = font.glyph(ch, 1);
    glyph.chunks(width).map(|row| row.iter().map(|&c| if c == 255 { '#' } else { '.' }).collect()).collect()
}

/// A window of these pixels, cut into the panes of `tree`, with a font of 6 by 13 at this scale.
fn view(tree: &Node, width: u32, height: u32, scale: u32, focus: u32) -> View {
    let (cell_w, cell_h) = (6 * scale, 13 * scale);
    let placed = tree.geometry(Rect { x: 0, y: 0, w: width, h: height }, (2 * cell_w, cell_h));
    let panes = placed.panes.iter().map(|&(id, rect)| PaneView {
        id,
        rect,
        cols: (rect.w / cell_w) as u16,
        rows: (rect.h / cell_h) as u16,
        cursor: (0, 0),
        cursor_visible: false,
        modes: 0,
        scroll: 0,
        history: 0,
        top: 100,
        title: String::new(),
    });
    View {
        size: Size { width, height, cell_w, cell_h },
        focus,
        panes: panes.collect(),
        borders: placed.borders,
        full: true,
        rows: Vec::new(),
        message: String::new(),
    }
}

fn one_pane(rows: Vec<(u32, u16, Row)>) -> Model {
    let mut view = view(&Node::Pane(0), 40, 30, 1, 0);
    view.rows = rows;
    let mut model = Model::default();
    model.apply(view);
    model
}

fn picture(model: &Model, config: &Config, scale: u32, selection: Option<&Selection>, focused: bool) -> Picture {
    let view = model.view.as_ref().unwrap();
    let mut picture = Picture::new(view.size.width, view.size.height);
    paint(&mut picture, model, config, &mut font(), scale, selection, focused);
    picture
}

/// The pixels of the cell at a column and row of a pane at the window's corner: `#` for `ink`, `.` for `paper`.
fn cell(picture: &Picture, x: u32, y: u32, ink: u32, paper: u32) -> Vec<String> {
    (y * 13..y * 13 + 13)
        .map(|py| {
            (x * 6..x * 6 + 6)
                .map(|px| match picture.at(px, py) {
                    p if p == 0xff00_0000 | ink => '#',
                    p if p == 0xff00_0000 | paper => '.',
                    p => panic!("pixel {px},{py} is {p:08x}, neither {ink:06x} nor {paper:06x}"),
                })
                .collect()
        })
        .collect()
}

#[test]
fn bdf_glyphs_come_out_dot_for_dot() {
    let mut font = font();
    assert_eq!((font.width(), font.height()), (6, 13));
    assert_eq!(dots(&mut font, 'A'), A);
    // Below the baseline, and a line that fills the cell's width so that it joins its neighbour.
    assert_eq!(dots(&mut font, 'g')[9..], [".####.", "....#.", "#...#.", ".###.."]);
    assert_eq!(dots(&mut font, '─')[6], "######");
    // What the font lacks is shown as the replacement character.
    let replacement = dots(&mut font, '\u{fffd}');
    assert_eq!(dots(&mut font, 'Z'), replacement);
    assert!(replacement.iter().any(|r| r.contains('#')));
    // A wide character gets two cells.
    assert_eq!(font.glyph('漢', 2).len(), 2 * 6 * 13);
}

#[test]
fn a_damaged_font_is_refused_and_never_panics() {
    for bad in [&b""[..], b"STARTFONT 2.1\n", b"FONTBOUNDINGBOX 0 0 0 0\n", b"FONTBOUNDINGBOX 99999 13 0 -2\n"] {
        assert!(Font::from_bdf(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
    }
    // Cut anywhere, and with a glyph that claims to lie far outside its cell.
    for end in (0..MINI.len()).step_by(7) {
        let _ = Font::from_bdf(&MINI[..end]);
    }
    let text = String::from_utf8_lossy(MINI).replace("BBX 6 13 0 -2", "BBX 2000000000 3 -2000000000 2000000000");
    if let Ok(mut font) = Font::from_bdf(text.as_bytes()) {
        assert_eq!(font.glyph('A', 1).len(), 6 * 13);
    }
}

#[test]
fn a_missing_font_falls_back_to_another_and_says_so() {
    let (mut font, message) = Font::load(Path::new("/nonexistent/no-such.bdf"));
    let message = message.expect("nothing was said");
    assert!(message.contains("/nonexistent/no-such.bdf"), "{message}");
    let (w, h) = (font.width(), font.height());
    assert!((4..=16).contains(&w) && (8..=32).contains(&h), "{w}x{h}");
    let glyph = font.glyph('A', 1);
    assert_eq!(glyph.len(), (w * h) as usize);
    assert!(glyph.iter().any(|&c| c > 128), "the fallback font draws nothing");
}

#[test]
fn theme_colours_come_out_pixel_for_pixel() {
    let config = Config::default();
    let styled = |ch, fg, bg, attrs| Cell::new(ch, Style { fg, bg, attrs });
    let row = Row {
        cells: vec![
            styled('A', Color::Default, Color::Default, 0),
            styled('A', Color::Index(1), Color::Index(4), 0),
            styled('A', Color::Rgb(1, 2, 3), Color::Index(15), 0),
            styled('A', Color::Default, Color::Default, grid::REVERSE),
            styled('A', Color::Default, Color::Default, grid::DIM),
            styled('A', Color::Index(196), Color::Index(232), grid::HIDDEN),
        ],
        wraps: false,
        saved: false,
    };
    let model = one_pane(vec![(0, 0, row)]);
    let picture = picture(&model, &config, 1, None, true);
    assert_eq!(cell(&picture, 0, 0, 0x00ff88, 0x000000), A);
    assert_eq!(cell(&picture, 1, 0, 0xcc0000, 0x3584e4), A);
    assert_eq!(cell(&picture, 2, 0, 0x010203, 0xffffff), A);
    assert_eq!(cell(&picture, 3, 0, 0x000000, 0x00ff88), A);
    assert_eq!(cell(&picture, 4, 0, 0x00a35a, 0x000000), A);
    // Hidden text is the colour it stands on.
    assert!((0..13).all(|y| (30..36).all(|x| picture.at(x, y) == 0xff08_0808)));
    // What is left of the window is the background.
    assert!((26..30).all(|y| (0..40).all(|x| picture.at(x, y) == 0xff00_0000)));
}

#[test]
fn lines_are_drawn_over_and_under_text_and_wide_text_takes_two_cells() {
    let config = Config::default();
    let underlined = Style { attrs: grid::UNDERLINE, ..Style::default() };
    let cells = vec![
        Cell::new(' ', underlined),
        Cell::new(' ', Style { attrs: grid::STRIKE, ..Style::default() }),
        Cell::new('A', Style { attrs: grid::BOLD, ..Style::default() }),
        Cell::new('漢', Style { bg: Color::Index(1), ..Style::default() }),
        Cell::new(SPACER, Style { bg: Color::Index(1), ..Style::default() }),
    ];
    let model = one_pane(vec![(0, 0, Row { cells, wraps: false, saved: false })]);
    let picture = picture(&model, &config, 1, None, true);
    let lines = |x| {
        let rows = cell(&picture, x, 0, 0x00ff88, 0x000000);
        (0..13).filter(|&y| rows[y] == "######").collect::<Vec<_>>()
    };
    assert_eq!(lines(0), [12]);
    assert_eq!(lines(1), [6]);
    // Bold is the same dots drawn again one to the right.
    assert_eq!(cell(&picture, 2, 0, 0x00ff88, 0x000000)[7], "######");
    assert_eq!(cell(&picture, 2, 0, 0x00ff88, 0x000000)[4], "##..##");
    assert_eq!(picture.at(4 * 6 + 5, 0), 0xffcc_0000);
}

#[test]
fn the_cursor_is_a_block_where_typing_goes_and_hollow_elsewhere() {
    let config = Config::default();
    let mut model = one_pane(vec![(0, 0, Row::plain("A", Style::default()))]);
    model.view.as_mut().unwrap().panes[0].cursor_visible = true;
    let block = picture(&model, &config, 1, None, true);
    // The same dots, now cut out of a block of the accent colour.
    assert_eq!(cell(&block, 0, 0, 0x000000, 0x00ff88), A);
    let hollow = picture(&model, &config, 1, None, false);
    let rows = cell(&hollow, 0, 0, 0x00ff88, 0x000000);
    assert_eq!((rows[0].as_str(), rows[12].as_str(), rows[1].as_str()), ("######", "######", "#....#"));
}

#[test]
fn selected_cells_are_shown_in_the_selection_colours() {
    let config = Config { selection_fg: 0x111111, selection_bg: 0x222222, ..Config::default() };
    let model =
        one_pane(vec![(0, 0, Row::plain("AAAA", Style::default())), (0, 1, Row::plain("AA", Style::default()))]);
    // Lines are numbered from the pane's top, 100. Dragged backwards, from the second line to the first.
    let selection = Selection { pane: 0, anchor: (101, 0), head: (100, 2) };
    let picture = picture(&model, &config, 1, Some(&selection), true);
    assert_eq!(cell(&picture, 1, 0, 0x00ff88, 0x000000), A);
    assert_eq!(cell(&picture, 2, 0, 0x111111, 0x222222), A);
    assert_eq!(cell(&picture, 0, 1, 0x111111, 0x222222), A);
    assert_eq!(cell(&picture, 1, 1, 0x00ff88, 0x000000), A);
}

#[test]
fn borders_are_one_pixel_and_marked_along_the_focused_pane() {
    let config = Config::default();
    let tree =
        Node::split(Axis::SideBySide, Node::Pane(0), Node::split(Axis::SideBySide, Node::Pane(1), Node::Pane(2)));
    let mut model = Model::default();
    model.apply(view(&tree, 99, 26, 1, 2));
    let picture = picture(&model, &config, 1, None, true);
    let borders: Vec<Rect> = model.view.as_ref().unwrap().borders.iter().map(|b| b.rect).collect();
    assert!(borders.iter().all(|b| b.w == 1 && b.h == 26), "{borders:?}");
    for (x, color) in [(borders[0].x, 0xff00_552d), (borders[1].x, 0xff00_ff88)] {
        assert!((0..26).all(|y| picture.at(x, y) == color), "border at {x}");
        assert_eq!((picture.at(x - 1, 5), picture.at(x + 1, 5)), (0xff00_0000, 0xff00_0000));
    }
}

#[test]
fn twice_the_scale_is_twice_the_dots() {
    let config = Config::default();
    let mut view = view(&Node::Pane(0), 24, 26, 2, 0);
    view.rows = vec![(0, 0, Row::plain("A", Style::default()))];
    let mut model = Model::default();
    model.apply(view);
    let twice = picture(&model, &config, 2, None, true);
    for y in 0..26 {
        for x in 0..12 {
            let ink = A[y as usize / 2].as_bytes()[x as usize / 2] == b'#';
            assert_eq!(twice.at(x, y) == 0xff00_ff88, ink, "{x},{y}");
        }
    }
}

#[test]
fn a_message_and_the_place_in_history_are_shown() {
    let config = Config::default();
    let mut model = one_pane(Vec::new());
    let view = model.view.as_mut().unwrap();
    view.message = "A".into();
    view.panes[0].scroll = 3;
    let picture = picture(&model, &config, 1, None, true);
    // The message in the error colour on the last row of the window, bold; the place at the top right.
    assert!((17..30).any(|y| picture.at(2, y) == 0xffff_3355), "no message");
    assert!((0..13).any(|y| (34..40).any(|x| picture.at(x, y) == 0xff00_ff88)), "no scroll mark");
}

#[test]
fn keys_are_sent_as_xterm_sends_them() {
    let plain = Mods::NONE;
    let shift_alt = Mods { alt: true, shift: true, ctrl: false };
    let all = Mods { alt: true, shift: true, ctrl: true };
    for (key, mods, modes, want) in [
        (Key::Char('a'), plain, 0, &b"a"[..]),
        (Key::Char('ą'), plain, 0, "ą".as_bytes()),
        (Key::Char('c'), Mods::CTRL, 0, b"\x03"),
        (Key::Char(' '), Mods::CTRL, 0, b"\0"),
        (Key::Char('\\'), Mods::CTRL, 0, b"\x1c"),
        (Key::Char('/'), Mods::CTRL, 0, b"\x1f"),
        (Key::Char('b'), Mods::ALT, 0, b"\x1bb"),
        (Key::Char('b'), shift_alt, 0, b"\x1bB"),
        (Key::Char('d'), Mods { alt: true, ctrl: true, shift: false }, 0, b"\x1b\x04"),
        (Key::Enter, plain, 0, b"\r"),
        (Key::Enter, Mods::ALT, 0, b"\x1b\r"),
        (Key::Tab, plain, 0, b"\t"),
        (Key::BackTab, plain, 0, b"\x1b[Z"),
        (Key::Backspace, plain, 0, b"\x7f"),
        (Key::Backspace, Mods::CTRL, 0, b"\x08"),
        (Key::Esc, plain, 0, b"\x1b"),
        (Key::Up, plain, 0, b"\x1b[A"),
        (Key::Up, plain, proto::APP_CURSOR, b"\x1bOA"),
        (Key::Left, Mods::CTRL, proto::APP_CURSOR, b"\x1b[1;5D"),
        (Key::Right, all, 0, b"\x1b[1;8C"),
        (Key::Home, plain, 0, b"\x1b[H"),
        (Key::End, plain, proto::APP_CURSOR, b"\x1bOF"),
        (Key::Delete, plain, 0, b"\x1b[3~"),
        (Key::Insert, plain, 0, b"\x1b[2~"),
        (Key::PageUp, plain, 0, b"\x1b[5~"),
        (Key::PageDown, Mods::CTRL, 0, b"\x1b[6;5~"),
        (Key::F(1), plain, 0, b"\x1bOP"),
        (Key::F(4), Mods::SHIFT, 0, b"\x1b[1;2S"),
        (Key::F(5), plain, 0, b"\x1b[15~"),
        (Key::F(12), plain, 0, b"\x1b[24~"),
        (Key::F(40), plain, 0, b""),
    ] {
        assert_eq!(encode(key, mods, modes), want, "{key:?} {mods:?} {modes}");
    }
}

#[test]
fn terminators_keys_split_close_and_move_the_focus() {
    let ctrl_shift = Mods { ctrl: true, shift: true, alt: false };
    for (key, mods, want) in [
        (Key::Char('o'), ctrl_shift, Shortcut::Tell(ToServer::Split(Axis::Stacked))),
        (Key::Char('e'), ctrl_shift, Shortcut::Tell(ToServer::Split(Axis::SideBySide))),
        (Key::Char('w'), ctrl_shift, Shortcut::Tell(ToServer::Close)),
        (Key::Char('c'), ctrl_shift, Shortcut::Copy),
        (Key::Char('v'), ctrl_shift, Shortcut::Paste),
        (Key::Left, Mods::ALT, Shortcut::Tell(ToServer::Focus(Dir::Left))),
        (Key::Right, Mods::ALT, Shortcut::Tell(ToServer::Focus(Dir::Right))),
        (Key::Up, Mods::ALT, Shortcut::Tell(ToServer::Focus(Dir::Up))),
        (Key::Down, Mods::ALT, Shortcut::Tell(ToServer::Focus(Dir::Down))),
        (Key::PageUp, Mods::SHIFT, Shortcut::Page(1)),
        (Key::PageDown, Mods::SHIFT, Shortcut::Page(-1)),
    ] {
        assert_eq!(shortcut(key, mods), Some(want), "{key:?} {mods:?}");
    }
    // Everything near them belongs to the program.
    for (key, mods) in [
        (Key::Char('o'), Mods::CTRL),
        (Key::Char('w'), Mods::CTRL),
        (Key::Char('c'), Mods::CTRL),
        (Key::Char('e'), Mods::SHIFT),
        (Key::Left, Mods::CTRL),
        (Key::Left, Mods::NONE),
        (Key::Left, Mods { alt: true, ctrl: true, shift: false }),
        (Key::PageUp, Mods::NONE),
        (Key::Insert, Mods::SHIFT),
    ] {
        assert_eq!(shortcut(key, mods), None, "{key:?} {mods:?}");
    }
}

/// Two panes side by side in 241 by 130 pixels: 0 to 119, the border at 120, 121 to 240.
fn two() -> View {
    view(&Node::split(Axis::SideBySide, Node::Pane(0), Node::Pane(1)), 241, 130, 1, 0)
}

fn told(acts: &[Act]) -> Vec<ToServer> {
    acts.iter().filter_map(|a| if let Act::Tell(m) = a { Some(m.clone()) } else { None }).collect()
}

#[test]
fn a_click_focuses_and_a_drag_selects() {
    let view = two();
    let mut mouse = Mouse::default();
    let acts = mouse.press(&view, Button::Left, (121 + 13, 14), Mods::NONE);
    assert_eq!(told(&acts), [ToServer::FocusPane(1)]);
    assert_eq!(mouse.selection, None, "a click alone selects nothing");
    assert!(mouse.motion(&view, (121 + 14, 15), Mods::NONE).is_empty());
    assert_eq!(mouse.selection, None, "still the same cell");
    mouse.motion(&view, (121 + 31, 40), Mods::NONE);
    let want = Selection { pane: 1, anchor: (101, 2), head: (103, 5) };
    assert_eq!(mouse.selection, Some(want));
    // Outside the pane it stops at the pane's edge, and asks for more history above it.
    mouse.motion(&view, (0, 200), Mods::NONE);
    assert_eq!(mouse.selection.unwrap().head, (109, 0));
    mouse.motion(&view, (121 + 31, 40), Mods::NONE);
    let acts = mouse.release(&view, Button::Left, (121 + 31, 40), Mods::NONE);
    assert_eq!(acts, [Act::Copy(want)], "what was selected becomes the primary selection");
    assert_eq!(mouse.selection, Some(want));
    assert!(mouse.motion(&view, (5, 5), Mods::NONE).is_empty());
    assert_eq!(mouse.selection, Some(want), "moving without the button changes nothing");
    mouse.press(&view, Button::Left, (5, 5), Mods::NONE);
    assert_eq!(mouse.selection, None, "the next click clears it");
    assert!(mouse.release(&view, Button::Left, (5, 5), Mods::NONE).is_empty());
    assert_eq!(mouse.press(&view, Button::Middle, (5, 5), Mods::NONE), [Act::PastePrimary]);
}

#[test]
fn a_selection_follows_what_scrolls_under_the_held_button_and_ends_with_the_numbering() {
    let mut view = two();
    let mut mouse = Mouse::default();
    mouse.press(&view, Button::Left, (1, 1), Mods::NONE);
    mouse.motion(&view, (30, 40), Mods::NONE);
    view.panes[0].top = 90;
    mouse.follow(&view);
    assert_eq!(mouse.selection.unwrap(), Selection { pane: 0, anchor: (100, 0), head: (93, 5) });
    // Rewrapping renumbers the lines, so what was selected means nothing any more.
    view.panes[0].cols -= 1;
    mouse.follow(&view);
    assert_eq!(mouse.selection, None);
}

#[test]
fn the_border_is_dragged_with_a_few_pixels_to_catch_it_by() {
    let view = two();
    let split = view.borders[0].split;
    let mut mouse = Mouse::default();
    assert_eq!(mouse.pointer(&view, (118, 50)), Pointer::ColResize);
    assert_eq!(mouse.pointer(&view, (110, 50)), Pointer::Text);
    assert!(told(&mouse.press(&view, Button::Left, (122, 50), Mods::NONE)).is_empty(), "no pane is clicked");
    assert_eq!(told(&mouse.motion(&view, (60, 70), Mods::NONE)), [ToServer::Drag { split, pos: 60 }]);
    assert!(mouse.motion(&view, (60, 90), Mods::NONE).is_empty(), "the border is there already");
    assert_eq!(mouse.pointer(&view, (60, 90)), Pointer::ColResize);
    assert!(mouse.release(&view, Button::Left, (60, 90), Mods::NONE).is_empty());
    assert!(mouse.motion(&view, (80, 90), Mods::NONE).is_empty());
    assert_eq!(mouse.selection, None);

    let tree = Node::split(Axis::Stacked, Node::Pane(0), Node::Pane(1));
    let stacked = view_of(&tree);
    let at = stacked.borders[0].rect.y;
    assert_eq!(mouse.pointer(&stacked, (10, at + 2)), Pointer::RowResize);
    mouse.press(&stacked, Button::Left, (10, at), Mods::NONE);
    let split = stacked.borders[0].split;
    assert_eq!(told(&mouse.motion(&stacked, (90, 30), Mods::NONE)), [ToServer::Drag { split, pos: 30 }]);
}

fn view_of(tree: &Node) -> View {
    view(tree, 241, 130, 1, 0)
}

#[test]
fn the_wheel_scrolls_the_pane_under_the_pointer() {
    let mut view = two();
    let mut mouse = Mouse::default();
    let scroll = |pane, by| [ToServer::ScrollPane { pane, by }];
    assert_eq!(told(&mouse.wheel(&view, (130, 10), -1, Mods::NONE)), scroll(1, 3));
    assert_eq!(told(&mouse.wheel(&view, (5, 10), 2, Mods::NONE)), scroll(0, -6));
    assert!(mouse.wheel(&view, (120, 10), 1, Mods::NONE).is_empty(), "the wheel on the border does nothing");
    // A full-screen program with no use for the mouse gets arrow keys.
    view.panes[0].modes = proto::ALTERNATE;
    assert_eq!(told(&mouse.wheel(&view, (5, 10), -1, Mods::NONE)), [ToServer::Input(b"\x1b[A".repeat(3))]);
    view.panes[0].modes = proto::ALTERNATE | proto::APP_CURSOR;
    assert_eq!(told(&mouse.wheel(&view, (5, 10), 1, Mods::NONE)), [ToServer::Input(b"\x1bOB".repeat(3))]);
}

#[test]
fn a_program_that_asked_for_the_mouse_gets_it_unless_shift_is_held() {
    let mut view = two();
    view.panes[0].modes = proto::MOUSE_CLICK | proto::MOUSE_SGR;
    let mut mouse = Mouse::default();
    let input = |text: &str| ToServer::Input(text.as_bytes().to_vec());
    // The fourth column, the third row.
    let at = (3 * 6 + 1, 2 * 13 + 1);
    assert_eq!(told(&mouse.press(&view, Button::Left, at, Mods::NONE)), [input("\x1b[<0;4;3M")]);
    assert!(mouse.motion(&view, (40, 40), Mods::NONE).is_empty(), "motion was not asked for");
    assert_eq!(told(&mouse.release(&view, Button::Left, at, Mods::NONE)), [input("\x1b[<0;4;3m")]);
    assert_eq!(told(&mouse.press(&view, Button::Right, at, Mods::CTRL)), [input("\x1b[<18;4;3M")]);
    mouse.release(&view, Button::Right, at, Mods::NONE);
    assert_eq!(told(&mouse.wheel(&view, at, -1, Mods::NONE)), [input("\x1b[<64;4;3M")]);
    assert_eq!(told(&mouse.wheel(&view, at, 1, Mods::NONE)), [input("\x1b[<65;4;3M")]);
    assert_eq!(mouse.selection, None);

    view.panes[0].modes |= proto::MOUSE_DRAG;
    mouse.press(&view, Button::Left, at, Mods::NONE);
    assert_eq!(told(&mouse.motion(&view, (31, 40), Mods::NONE)), [input("\x1b[<32;6;4M")]);
    assert!(mouse.motion(&view, (32, 41), Mods::NONE).is_empty(), "the same cell");
    mouse.release(&view, Button::Left, (31, 40), Mods::NONE);

    // Without the SGR form the old one is used, which has no room past column 223.
    view.panes[0].modes = proto::MOUSE_CLICK;
    assert_eq!(
        told(&mouse.press(&view, Button::Middle, at, Mods::NONE)),
        [ToServer::Input(b"\x1b[M!$#".to_vec())]
    );
    assert_eq!(
        told(&mouse.release(&view, Button::Middle, at, Mods::NONE)),
        [ToServer::Input(b"\x1b[M#$#".to_vec())]
    );

    // Shift keeps the mouse for the window.
    let acts = mouse.press(&view, Button::Left, at, Mods::SHIFT);
    assert!(told(&acts).is_empty(), "{acts:?}");
    mouse.motion(&view, (50, 40), Mods::SHIFT);
    assert!(mouse.selection.is_some());
    mouse.release(&view, Button::Left, (50, 40), Mods::SHIFT);

    // A pane that is clicked while another has the focus gets the focus first.
    view.panes[1].modes = proto::MOUSE_CLICK | proto::MOUSE_SGR;
    let acts = mouse.press(&view, Button::Left, (125, 0), Mods::NONE);
    assert_eq!(told(&acts), [ToServer::FocusPane(1), input("\x1b[<0;1;1M")]);
}

/// How long the processor takes to paint a window of 1920 by 1080 full of text. There is no painting of only
/// what changed: a one-line change costs the same.
/// `cargo test --release --features window --test window_parts frame_times -- --ignored --nocapture`
#[test]
#[ignore = "measures, checks nothing"]
fn frame_times() {
    let mut view = view(&Node::Pane(0), 1920, 1080, 1, 0);
    let (cols, rows) = (view.panes[0].cols, view.panes[0].rows);
    let letters = ['A', 'g', '\u{2500}'];
    let line = |y: u16| Row {
        cells: (0..cols).map(|x| Cell::new(letters[usize::from(x + y) % 3], Style::default())).collect(),
        wraps: false,
        saved: false,
    };
    view.rows = (0..rows).map(|y| (0, y, line(y))).collect();
    let mut model = Model::default();
    model.apply(view);
    let (config, mut font) = (Config::default(), font());
    let mut picture = Picture::new(1920, 1080);
    let mut times: Vec<_> = (0..101)
        .map(|_| {
            let start = std::time::Instant::now();
            paint(&mut picture, &model, &config, &mut font, 1, None, true);
            std::hint::black_box(&picture.pixels);
            start.elapsed()
        })
        .collect();
    times.sort();
    println!("{cols}x{rows} cells, 1920x1080: median {:?}, worst {:?}", times[50], times[100]);
}
