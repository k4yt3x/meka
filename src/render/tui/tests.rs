use super::*;

/// A code row says how it copies: its code's first column, past the shade's margin and the
/// hang of the list it sits in, its width, and whether it continues the row above; the
/// block's padding copies as nothing and the prose around it as text.
#[test]
fn a_code_block_s_rows_say_how_they_copy() {
    let source = format!("- item\n\n  ```\n  {}\n  ```\n", "x".repeat(70));
    let copies: Vec<RowCopy> = markdown_rows(&source, 40)
        .into_iter()
        .map(|(_, copy)| copy)
        .collect();
    assert_eq!(copies, vec![
        RowCopy::Text,
        RowCopy::Text,
        RowCopy::Padding,
        RowCopy::Code {
            from: 3,
            columns: 36,
            continues: false
        },
        RowCopy::Code {
            from: 3,
            columns: 34,
            continues: true
        },
        RowCopy::Padding,
    ]);
}

fn png_of(pixels: &image::RgbaImage) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(pixels.clone())
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("encode");
    bytes
}

/// An image draws in half-block cells, a top and a bottom pixel to each: two opaque pixels are
/// `▀` over the bottom's color, a transparent half leaves the terminal's own background, and an
/// image is scaled to the width and the row cap with its proportions kept, and never grown.
#[test]
fn a_picture_is_drawn_in_half_blocks_scaled_to_fit() {
    let red = image::Rgba([255, 0, 0, 255]);
    let blue = image::Rgba([0, 0, 255, 255]);
    let pixels = image::RgbaImage::from_fn(2, 2, |x, y| match (x, y) {
        (0, 0) => red,
        (1, 0) => image::Rgba([0, 0, 0, 0]),
        _ => blue,
    });
    let rows = picture_rows(&Picture::from_bytes(&png_of(&pixels)), 60).expect("decoded");
    let [row] = rows.as_slice() else {
        panic!("two pixels tall is one row: {rows:?}");
    };
    let cells: Vec<(&str, Option<Color>, Option<Color>)> = row
        .spans
        .iter()
        .map(|span| (span.content.as_ref(), span.style.fg, span.style.bg))
        .collect();
    assert_eq!(cells, vec![
        (
            "▀",
            Some(Color::Rgb(255, 0, 0)),
            Some(Color::Rgb(0, 0, 255))
        ),
        ("▄", Some(Color::Rgb(0, 0, 255)), None),
    ]);
    let wide = Picture::from_bytes(&png_of(&image::RgbaImage::from_pixel(400, 100, red)));
    let rows = picture_rows(&wide, 60).expect("decoded");
    assert_eq!(rows.len(), 8, "60 by 15 pixels");
    assert!(rows.iter().all(|row| row.spans.len() == 60), "{rows:?}");
    let tall = Picture::from_bytes(&png_of(&image::RgbaImage::from_pixel(10, 400, red)));
    assert_eq!(
        picture_rows(&tall, 60).expect("decoded").len(),
        PICTURE_ROWS as usize
    );
    let mut gray = Vec::new();
    image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(400, 100, image::Luma([200])))
        .write_to(
            &mut std::io::Cursor::new(&mut gray),
            image::ImageFormat::Png,
        )
        .expect("encode");
    let rows = picture_rows(&Picture::from_bytes(&gray), 60).expect("decoded");
    assert_eq!(
        rows.len(),
        8,
        "an image with no transparency scales the same"
    );
    assert_eq!(
        rows[0].spans[0].style.fg,
        Some(Color::Rgb(200, 200, 200)),
        "{rows:?}"
    );
}

/// An image that records it was taken turned is drawn the way up it was taken: a red pixel
/// left of a blue one, in an image whose orientation turns it a quarter clockwise, is red over
/// blue.
#[test]
fn a_picture_is_drawn_the_way_up_its_image_records() {
    let red = image::Rgba([255, 0, 0, 255]);
    let blue = image::Rgba([0, 0, 255, 255]);
    let png = png_of(&image::RgbaImage::from_fn(2, 1, |x, _| {
        if x == 0 { red } else { blue }
    }));
    // A big-endian TIFF header and one entry: orientation (0x0112), a short, 6.
    let exif: [u8; 26] = [
        0x4D, 0x4D, 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x12, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let crc = |bytes: &[u8]| {
        let mut crc: u32 = 0xFFFF_FFFF;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    };
    let mut chunk = b"eXIf".to_vec();
    chunk.extend_from_slice(&exif);
    let mut turned = png[..33].to_vec();
    turned.extend_from_slice(&(exif.len() as u32).to_be_bytes());
    turned.extend_from_slice(&chunk);
    turned.extend_from_slice(&crc(&chunk).to_be_bytes());
    turned.extend_from_slice(&png[33..]);
    let rows = picture_rows(&Picture::from_bytes(&turned), 60).expect("decoded");
    let cells: Vec<(&str, Option<Color>, Option<Color>)> = rows
        .iter()
        .flat_map(|row| &row.spans)
        .map(|span| (span.content.as_ref(), span.style.fg, span.style.bg))
        .collect();
    assert_eq!(cells, vec![(
        "▀",
        Some(Color::Rgb(255, 0, 0)),
        Some(Color::Rgb(0, 0, 255))
    )]);
}

/// An image with nothing opaque enough to draw stands as its label, as one that will not
/// decode does, rather than as rows of nothing.
#[test]
fn a_picture_with_nothing_to_draw_is_its_label() {
    let faint = Picture::from_bytes(&png_of(&image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([10, 20, 30, 64]),
    )));
    assert!(picture_rows(&faint, 60).is_none());
    assert_eq!(faint.label(), "[image 4x4]");
}

/// An image whose pixels will not decode stands as its label, with the size its header states
/// when it states one.
#[test]
fn a_picture_that_will_not_decode_is_its_label() {
    let bytes = png_of(&image::RgbaImage::from_pixel(
        1280,
        720,
        image::Rgba([1, 2, 3, 255]),
    ));
    let cut = Picture::from_bytes(&bytes[..bytes.len() / 2]);
    assert!(picture_rows(&cut, 60).is_none());
    assert_eq!(cut.label(), "[image 1280x720]");
    assert_eq!(Picture::from_bytes(b"not an image").label(), "[image]");
}

/// Scaling weighs each color by its opacity: an opaque color averaged with transparent pixels
/// keeps its hue, whatever color a transparent pixel stores, black or another, when a picture
/// is drawn and when its kept copy is shrunk, in its own pixel type, gray with opacity too.
#[test]
fn scaling_keeps_an_edge_against_transparency_its_color() {
    let orange = image::Rgba([250, 180, 135, 255]);
    let near = |got: &[u8], want: &[u8]| {
        got.iter()
            .zip(want)
            .all(|(got, want)| got.abs_diff(*want) <= 2)
    };
    for clear in [image::Rgba([0, 0, 0, 0]), image::Rgba([0, 0, 255, 0])] {
        let pixels = image::RgbaImage::from_fn(3, 3, |x, _| if x < 2 { orange } else { clear });
        let drawn = scaled(
            pixels.clone(),
            (1, 1),
            image::imageops::FilterType::Triangle,
        );
        let kept = shrunk(image::DynamicImage::ImageRgba8(pixels), (1, 1)).into_rgba8();
        for (how, out) in [("drawn", drawn), ("kept", kept)] {
            let pixel = out.get_pixel(0, 0);
            assert!(pixel.0[3] > 0, "{clear:?} {how}: {pixel:?}");
            assert!(
                near(&pixel.0[..3], &orange.0[..3]),
                "{clear:?} {how}: {pixel:?}"
            );
        }
    }
    let gray = image::LumaA([200u8, 255]);
    let pixels =
        image::GrayAlphaImage::from_fn(
            3,
            3,
            |x, _| {
                if x < 2 { gray } else { image::LumaA([0, 0]) }
            },
        );
    let kept = shrunk(image::DynamicImage::ImageLumaA8(pixels), (1, 1));
    let image::DynamicImage::ImageLumaA8(kept) = kept else {
        panic!("shrunk in its own type: {kept:?}");
    };
    let pixel = kept.get_pixel(0, 0);
    assert!(
        pixel.0[1] > 0 && near(&pixel.0[..1], &gray.0[..1]),
        "{pixel:?}"
    );
}

fn plain(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// The approval's body is the call's arguments as a tree under its row, the program first
/// behind `$`, in the foreground: the connectors are what is dimmed, the words the user is
/// authorizing are not.
#[test]
fn the_approval_body_is_the_call_s_arguments_as_a_tree() {
    let input = serde_json::json!({"path": "a.txt", "content": "a"});
    let rows = approval_rows("file_write", &input, 40);
    assert_eq!(plain(&rows), vec!["  │ path: a.txt", "  └ content: a"]);
    for row in &rows {
        assert_eq!(
            row.spans[0].style,
            gray(),
            "the connector is dimmed: {row:?}"
        );
        assert_eq!(
            row.spans[1].style,
            Style::default(),
            "the argument is in the foreground: {row:?}"
        );
    }
    let command = serde_json::json!({"command": "make\nmake install", "timeout_ms": 5});
    assert_eq!(plain(&approval_rows("shell_execute", &command, 40)), vec![
        "  $ make",
        "  │ make install",
        "  └ timeout_ms: 5"
    ]);
}

/// A loose list, whose items the source separates with blank lines, keeps its bullets and
/// the blank between items; a tight one keeps its items flush.
#[test]
fn a_loose_list_keeps_its_bullets_and_its_blanks() {
    let rows = plain(&markdown_lines(
        "## Today\n\n- **One**: first thing.\n\n- **Two**: second thing.\n\n## Next\n\n- Three\n",
        60,
    ));
    assert_eq!(
        rows,
        vec![
            "Today",
            "",
            "• One: first thing.",
            "",
            "• Two: second thing.",
            "",
            "Next",
            "",
            "• Three",
        ],
        "{rows:?}"
    );
    let tight = plain(&markdown_lines("- **A**: one\n- **B**: two\n", 60));
    assert_eq!(tight, vec!["• A: one", "• B: two"]);
}

/// A bullet that does not fit keeps its hanging indent on the rows it wraps onto, which is the
/// layout a width-blind renderer loses.
#[test]
fn a_wrapped_bullet_keeps_its_hanging_indent() {
    let rows = plain(&markdown_lines(
        "- a bullet whose text runs past the width it was given to wrap in\n",
        30,
    ));
    assert!(rows.len() >= 2, "{rows:?}");
    assert!(rows[0].trim_start().starts_with('•'), "{rows:?}");
    assert!(
        rows[1].starts_with("  ") && !rows[1].trim_start().starts_with('•'),
        "the continuation row is indented under the text, not the bullet: {rows:?}"
    );
    assert!(rows.iter().all(|row| display_width(row) <= 30), "{rows:?}");
}

/// A code block is drawn as written whatever opens it, behind its shade's margin: a `#` line
/// in a tilde fence or in an indented block is code, not a heading owed a blank row.
#[test]
fn a_code_block_s_rows_are_drawn_as_written() {
    assert_eq!(
        plain(&markdown_lines("~~~sh\n# comment\necho hi\n~~~\n", 40)),
        vec!["", " # comment", " echo hi", ""]
    );
    assert_eq!(
        plain(&markdown_lines("    # indented\n    echo\n", 40)),
        vec!["", " # indented", " echo", ""]
    );
}

/// Prose never draws a row of nothing: spaces wider than the width, as an indented line of
/// raw HTML can open with, go with the break.
#[test]
fn prose_draws_no_empty_row() {
    let rows = plain(&markdown_lines(
        "<div>\n                              <span>inner</span>\n</div>\n",
        MIN_OUTPUT_WIDTH,
    ));
    assert!(rows.iter().all(|row| !row.is_empty()), "{rows:?}");
}

/// An item hangs under its own text whatever its marker, a number right-aligned to the widest
/// in its list as a bullet does, and every block nested in it hangs there too: a list, a
/// paragraph after that list, a fenced block.
#[test]
fn a_wrapped_item_hangs_under_its_text_and_so_do_its_blocks() {
    let rows = plain(&markdown_lines(
        "9. nine\n10. a tenth item whose text runs past the width it is laid out at\n",
        30,
    ));
    assert_eq!(rows, vec![
        " 9. nine",
        "10. a tenth item whose text",
        "    runs past the width it is",
        "    laid out at",
    ]);
    let rows = plain(&markdown_lines(
        "1. one\n   - a nested bullet that runs past the width\n\n   a later paragraph of the \
             item\n\n   ```sh\n   echo hi\n   ```\n",
        30,
    ));
    assert_eq!(rows, vec![
        "1. one",
        "",
        "   • a nested bullet that runs",
        "     past the width",
        "",
        "   a later paragraph of the",
        "   item",
        "",
        "",
        "    echo hi",
        "",
    ]);
}

/// A row breaks at a space and nowhere else a word goes on: not between `(` and the code span
/// it opens, however the style changes there.
#[test]
fn a_change_of_style_inside_a_word_is_no_place_to_break() {
    let rows = plain(&markdown_lines(
        "falls back by design (`xdp-portal-config.c` in it).\n",
        30,
    ));
    assert_eq!(rows, vec![
        "falls back by design",
        "(xdp-portal-config.c in it)."
    ]);
}

/// A row that fills the width up to a space breaks at that space, not at the one before it.
#[test]
fn a_row_full_up_to_a_space_breaks_at_that_space() {
    assert_eq!(plain(&wrap_line(&Line::from("aaa bbb ccc"), 7)), vec![
        "aaa bbb", "ccc"
    ]);
    assert_eq!(
        plain(&markdown_lines("aaaaaaaaa bbbbbbbbbb ccc\n", 20)),
        vec!["aaaaaaaaa bbbbbbbbbb", "ccc"]
    );
}

/// A quote's bar is on every row of what it holds: a list in it, and the blank between its
/// blocks.
#[test]
fn a_quote_bars_every_row_it_holds() {
    let rows = plain(&markdown_lines(
        "> A quote.\n>\n> - an item in it that runs past the width\n",
        30,
    ));
    assert_eq!(rows, vec![
        "▐ A quote.",
        "▐",
        "▐ • an item in it that runs",
        "▐   past the width",
    ]);
}

/// A link's destination follows its text unless the text is the destination: an autolink, an
/// email and a link written with its own URL as its text each show it once, and an image
/// inside a link shows its own and the link's.
#[test]
fn a_link_shows_its_destination_once() {
    let rows = plain(&markdown_lines(
        "<https://a.example> [https://b.example](https://b.example) <me@c.example> \
             [docs](https://d.example)\n",
        200,
    ));
    assert_eq!(rows, vec![
        "https://a.example https://b.example me@c.example docs (https://d.example)"
    ]);
    assert_eq!(
        plain(&markdown_lines(
            "[![build](https://e.example/badge.svg)](https://e.example)\n",
            200
        )),
        vec!["build (https://e.example/badge.svg) (https://e.example)"],
        "a linked image shows where both go"
    );
    assert_eq!(
        plain(&markdown_lines("see [](https://f.example) here\n", 200)),
        vec!["see https://f.example here"],
        "a link with no text shows its destination as its text"
    );
}

/// Text written without spaces breaks between its characters where the Unicode line-breaking
/// algorithm allows, so a row is filled rather than left with the word before it; a closing
/// mark never starts a row, so the character before it goes down with it.
#[test]
fn ideographic_text_breaks_between_its_characters() {
    let rows = plain(&markdown_lines(
        "Wide: 中文字符的换行测试，这是一段很长的中文文本。\n",
        24,
    ));
    assert_eq!(rows, vec![
        "Wide: 中文字符的换行测",
        "试，这是一段很长的中文文",
        "本。"
    ]);
}

/// An emoji a presentation selector widens is measured as a terminal draws it, two columns,
/// so no row of them is wider than its width, in prose or in a table.
#[test]
fn an_emoji_is_measured_as_it_is_drawn() {
    for source in [
        format!("{}\n", "\u{26a0}\u{fe0f} ".repeat(10)),
        "| \u{2714}\u{fe0f} done | b |\n|---|---|\n| x | y |\n".to_string(),
    ] {
        for lines in [markdown_lines(&source, 20), thinking_lines(&source, 20)] {
            for row in plain(&lines) {
                assert!(display_width(&row) <= 20, "{row:?}");
            }
        }
    }
    let rows = plain(&markdown_lines(
        "| \u{2714}\u{fe0f} done | b |\n|---|---|\n| x | y |\n",
        40,
    ));
    assert_eq!(
        display_width(&rows[0]),
        display_width(&rows[1]),
        "the header and its rule are as wide: {rows:?}"
    );
}

/// No row is wider than the width it was laid out at, however deep its nesting: past the
/// depth an indent leaves room for, an item's marker takes a row of its own and a quote drops
/// its bar, and the blocks keep the width.
#[test]
fn no_row_is_wider_than_its_width_however_deep_the_nesting() {
    let mut source = String::new();
    for depth in 0..12 {
        source.push_str(&format!(
            "{}- level {depth} with a few words to wrap\n",
            "  ".repeat(depth)
        ));
    }
    source.push_str("\n> > > > > > > > > > a deeply quoted line of words\n");
    for width in MIN_OUTPUT_WIDTH..=40 {
        for lines in [
            markdown_lines(&source, width),
            thinking_lines(&source, width),
        ] {
            for row in plain(&lines) {
                assert!(display_width(&row) <= width, "{width}: {row:?}");
            }
        }
    }
}

/// Quotes and lists nest as deep as the tree allows and no deeper: past it a marker is text
/// in the deepest container kept, on the row the source wrote it on, and an ordered item
/// keeps its number, so what a model wrote is all there and none of it adds a level.
#[test]
fn a_container_past_the_depth_is_read_as_text() {
    let depth = markdown::MAX_CONTAINER_DEPTH;
    let bars = "▐ ".repeat(depth);
    assert_eq!(
        plain(&markdown_lines(
            &format!("{} deep\n", ">".repeat(depth + 3)),
            200
        )),
        vec![format!("{bars}> > > deep")]
    );
    // A list is two levels, the list and its item.
    assert_eq!(
        plain(&markdown_lines(
            &format!("{}deep\n", "- ".repeat(depth / 2 + 2)),
            200
        )),
        vec![format!("{}- - deep", "• ".repeat(depth / 2))]
    );
    let quotes = ">".repeat(depth);
    let rows = plain(&markdown_lines(
        &format!("{quotes} 3. three\n{quotes} 4. four\n"),
        200,
    ));
    assert_eq!(rows.first(), Some(&format!("{bars}3. three")), "{rows:?}");
    assert_eq!(rows.last(), Some(&format!("{bars}4. four")), "{rows:?}");
}

/// A list as deep as any document nests is a list at every level: a list and its item are a
/// container each, and the depth has room for thirty of both.
#[test]
fn a_list_thirty_levels_deep_nests_at_every_level() {
    assert_eq!(
        plain(&markdown_lines(&format!("{}deep\n", "- ".repeat(30)), 200)),
        vec![format!("{}deep", "• ".repeat(30))]
    );
}

/// Text nested deeper than any document is laid out on the stack a runtime worker has: one
/// line of `>` or of `- ` opens a container per marker, and a layout that went down a level
/// for each would run out of stack there, which ends the process.
#[test]
fn nesting_without_bound_is_laid_out_on_a_worker_s_stack() {
    for marker in [">", "- "] {
        let source = format!("{}deep\n", marker.repeat(50_000));
        let rows = std::thread::Builder::new()
            .stack_size(2 * meka_base::text::MIB)
            .spawn(move || plain(&markdown_lines(&source, 80)))
            .expect("a thread")
            .join()
            .expect("laid out");
        assert!(
            rows.last().is_some_and(|row| row.ends_with("deep")),
            "{marker:?}: the text is all there"
        );
    }
}

/// A fenced block is highlighted by its language rather than painted flat, and the fence lines
/// themselves are not shown as text.
/// A fenced row wider than the width folds inside its shade's margins with every character
/// kept: a code line's spaces are content, so the fold is at a column and never at a space,
/// and the indentation stays on the first row.
#[test]
fn a_fenced_row_wider_than_the_width_folds_at_a_column() {
    let source = format!("```bash\n    --flag={}\n```\n", "x".repeat(100));
    for lines in [markdown_lines(&source, 60), thinking_lines(&source, 60)] {
        let rows = plain(&lines);
        let [above, first, second, below] = rows.as_slice() else {
            panic!("two rows between the shade's padding: {rows:?}");
        };
        assert!(above.is_empty() && below.is_empty(), "{rows:?}");
        assert_eq!(first.chars().count(), 59, "{rows:?}");
        assert!(first.starts_with("     --flag=xxx"), "{rows:?}");
        assert_eq!(
            [first, second]
                .map(|row| row.strip_prefix(' ').unwrap_or(row))
                .concat(),
            format!("    --flag={}", "x".repeat(100))
        );
    }
}

/// A tab is four columns on every surface the screen draws, since the screen hands cells to
/// the terminal and a tab among them is dropped with the indentation it carried: a fenced
/// row, prose, a command, shell output, a diff line and plain text.
#[test]
fn a_tab_is_four_columns_on_every_surface() {
    assert_eq!(plain(&markdown_lines("```go\n\tx := 1\n```\n", 60)), vec![
        "",
        "     x := 1",
        ""
    ]);
    assert_eq!(plain(&thinking_lines("```\n\ty\n```\n", 60)), vec![
        "", "     y", ""
    ]);
    let prose = plain(&markdown_lines("a\tb\n", 60));
    assert!(
        prose.iter().all(|row| !row.contains('\t')) && prose[0].contains("a    b"),
        "{prose:?}"
    );
    assert_eq!(plain(&ansi_lines("\x1b[31m\tout\x1b[0m", 60)), vec![
        "    out"
    ]);
    assert_eq!(plain(&plain_lines("\tp", 60, Style::default())), vec![
        "    p"
    ]);
    assert_eq!(plain(&command_rows("\tmake", "bash", 60)), vec!["    make"]);
    let diff = plain(&change_rows(
        &meka_base::conversation::Change::between(None, Some("\tnew\n")),
        60,
    ));
    assert!(
        diff.iter().any(|row| row.ends_with("+     new")) && !diff.concat().contains('\t'),
        "{diff:?}"
    );
}

#[test]
fn a_fenced_block_is_highlighted_and_its_fences_are_not_text() {
    let lines = markdown_lines("Before.\n\n```rust\nlet x = 1;\n```\n\nAfter.\n", 60);
    let rows = plain(&lines);
    assert!(
        rows.iter().any(|row| row.contains("let x = 1;")),
        "{rows:?}"
    );
    assert!(rows.iter().all(|row| !row.contains("```")), "{rows:?}");
    let code = lines
        .iter()
        .find(|line| line.spans.iter().any(|span| span.content.contains("let")))
        .expect("the code row");
    assert!(
        code.spans.iter().any(|span| span.style.fg.is_some()),
        "the row is colored by the grammar: {code:?}"
    );
    assert!(rows.contains(&"Before.".to_string()) && rows.contains(&"After.".to_string()));
    let code = rows
        .iter()
        .position(|row| row.contains("let x"))
        .expect("the code row");
    assert_eq!(&rows[code - 3..=code + 3], &[
        "Before.",
        "",
        "",
        " let x = 1;",
        "",
        "",
        "After."
    ]);
    for (index, line) in lines.iter().enumerate() {
        let shaded = line
            .spans
            .iter()
            .all(|span| span.style.bg == Some(CODE_BACKGROUND));
        if (code - 1..=code + 1).contains(&index) {
            assert!(
                shaded
                    && line
                        .spans
                        .iter()
                        .map(|span| display_width(&span.content))
                        .sum::<usize>()
                        == 60,
                "the block and a row above and below it are on the shade across the width: \
                     {line:?}"
            );
        } else {
            assert!(
                line.spans.iter().all(|span| span.style.bg.is_none()),
                "the prose around it is not: {line:?}"
            );
        }
    }
}

/// Emphasis is weight, not hue: a bold word is bold in the plain foreground, an italic one
/// italic, and only inline code takes the accent. Red is left to errors.
#[test]
fn emphasis_is_weight_and_code_is_the_accent() {
    let lines = markdown_lines("Some **bold** and *italic* and `code` here.\n", 60);
    let span = |needle: &str| {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("a span holding {needle:?}: {lines:?}"))
            .clone()
    };
    let bold = span("bold");
    assert!(bold.style.add_modifier.contains(Modifier::BOLD), "{bold:?}");
    assert_eq!(bold.style.fg, None, "{bold:?}");
    let italic = span("italic");
    assert!(
        italic.style.add_modifier.contains(Modifier::ITALIC),
        "{italic:?}"
    );
    assert_eq!(italic.style.fg, None, "{italic:?}");
    assert_eq!(span("code").style.fg, Some(ACCENT));
    assert!(
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .all(|span| span.style.fg != Some(Color::Red)),
        "nothing in an answer is red: {lines:?}"
    );
}

/// Fenced code is colored from the terminal's sixteen, never from a shipped theme's RGB: a
/// comment is the gray of the chrome, a keyword and a string each take one slot, and the
/// rest is the plain foreground.
#[test]
fn fenced_code_takes_the_terminal_s_palette() {
    let lines = code_lines(
        &["// note".to_string(), "let x = \"hi\";".to_string()],
        Some("rust"),
    );
    let fg = |needle: &str| {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("a span holding {needle:?}: {lines:?}"))
            .style
            .fg
    };
    assert_eq!(fg("note"), Some(Color::Indexed(8)));
    assert_eq!(fg("let"), Some(Color::Indexed(4)));
    assert_eq!(fg("hi"), Some(Color::Indexed(2)));
    assert_eq!(fg("x"), None, "an identifier is the plain foreground");
    assert!(
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .all(|span| !matches!(span.style.fg, Some(Color::Rgb(..)))),
        "no RGB reaches the screen: {lines:?}"
    );
}

/// No glyph the screen draws has an emoji presentation, so none is drawn as a picture by a
/// terminal that has them: the mark in the gutter stays one cell in the row's own color.
#[test]
fn no_gutter_glyph_is_an_emoji() {
    let is_emoji_range = |character: char| {
        matches!(
            character as u32,
            0x2600..=0x27BF | 0x2B00..=0x2BFF | 0x1F000..=0x1FAFF | 0xFE0F
        )
    };
    for glyph in [
        COMPOSER_BAR,
        ACT_GLYPH,
        WARNING_GLYPH,
        ERROR_GLYPH,
        FOLDED_GLYPH,
        OPENED_GLYPH,
        crate::host::tui::view::BACK_TO_BOTTOM,
    ] {
        assert!(
            !glyph.chars().any(is_emoji_range),
            "{glyph:?} would draw as a picture"
        );
    }
    for glyph in [BULLET, QUOTE_BAR, RULE, TABLE_RULE] {
        assert!(!is_emoji_range(glyph), "{glyph:?} would draw as a picture");
    }
    use meka_base::checklist::{ChecklistItem, ChecklistStatus};
    let items: Vec<ChecklistItem> = [
        ChecklistStatus::InProgress,
        ChecklistStatus::Pending,
        ChecklistStatus::Deferred,
    ]
    .into_iter()
    .map(|status| ChecklistItem {
        id: 1,
        text: "item".into(),
        status,
        reason: None,
        task: None,
    })
    .collect();
    for row in plain(&checklist_rows(&items, 40)) {
        assert!(!row.chars().any(is_emoji_range), "{row:?}");
    }
}

/// A heading is bold in the plain foreground: structure by weight, not by color.
#[test]
fn a_heading_is_bold_and_uncolored() {
    let lines = markdown_lines("## Project state\n\nText.\n", 60);
    let heading = lines
        .iter()
        .find(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("Project"))
        })
        .expect("the heading");
    let span = heading
        .spans
        .iter()
        .find(|span| span.content.contains("Project"))
        .expect("its span");
    assert!(
        span.style.add_modifier.contains(Modifier::BOLD),
        "{heading:?}"
    );
    assert_eq!(span.style.fg, None, "{heading:?}");
}

/// A table is laid out with two columns between its cells, a rule under each header cell and
/// nothing at its edges, a header cell centered over its column.
#[test]
fn a_table_has_a_gap_between_its_cells_and_a_rule_under_its_header() {
    let rows = plain(&markdown_lines(
        "| Area | State |\n|---|---|\n| Build | green |\n",
        40,
    ));
    assert_eq!(
        rows,
        vec!["Area   State", "─────  ─────", "Build  green"],
        "{rows:?}"
    );
}

/// A table too wide for the width gives each column its longest word first, so an identifier
/// stays whole and the prose beside it wraps, at spaces, in what is left; a word too wide for
/// any column gives up its own columns, not the words beside it.
#[test]
fn a_table_too_wide_keeps_its_words_whole() {
    let rows = plain(&markdown_lines(
        "| Key | What it does |\n|---|---|\n| `session.context_window` | The window a session \
             is measured against |\n",
        40,
    ));
    assert_eq!(rows, vec![
        "         Key              What it does",
        "──────────────────────  ────────────────",
        "session.context_window  The window a",
        "                        session is",
        "                        measured against",
    ]);
    let rows = plain(&markdown_lines(
        "| Link | Note |\n|---|---|\n| https://example.com/a/very/long/path/that/goes/on/and/on | \
             describing everything here |\n",
        40,
    ));
    for word in ["describing", "everything"] {
        assert!(
            rows.iter().any(|row| row.contains(word)),
            "a word that fits its column stays whole beside one too wide for it: {rows:?}"
        );
    }
    for width in MIN_OUTPUT_WIDTH..=40 {
        let rows = plain(&markdown_lines(
            "| a | b | c |\n|---|---|---|\n| one two | three four five | six |\n",
            width,
        ));
        assert!(
            rows.iter().all(|row| display_width(row) <= width),
            "{width}: {rows:?}"
        );
    }
}

/// Reasoning is one gray throughout, code included, so it reads as a footnote beside the
/// answer: the terminal's dark gray, and on a code block's shade the gray it does not swallow.
#[test]
fn reasoning_is_gray_throughout() {
    let lines = thinking_lines("Some **thought**.\n\n```rust\nlet x = 1;\n```\n", 60);
    for line in &lines {
        for span in &line.spans {
            if span.content.trim().is_empty() {
                continue;
            }
            let gray = match span.style.bg {
                Some(CODE_BACKGROUND) => DIM_ON_SHADE,
                _ => Color::DarkGray,
            };
            assert_eq!(span.style.fg, Some(gray), "{line:?}");
        }
    }
}

/// Plain text wraps at the width and keeps its row breaks.
#[test]
fn plain_text_wraps_and_keeps_its_breaks() {
    let rows = plain(&plain_lines(
        "one two three four five six\n\nseven",
        12,
        Style::default(),
    ));
    assert!(rows.len() >= 4, "{rows:?}");
    assert!(rows.iter().all(|row| display_width(row) <= 12), "{rows:?}");
    assert_eq!(rows.last().map(String::as_str), Some("seven"));
}

/// Escapes in tool output become styles rather than text, and a row longer than the width
/// wraps with its style rather than being clipped.
#[test]
fn ansi_output_keeps_its_color_and_wraps_at_the_width() {
    let lines = ansi_lines("\x1b[31mred\x1b[0m plain", 40);
    let rows = plain(&lines);
    assert_eq!(rows, vec!["red plain"]);
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Red));

    let long = ansi_lines(
        "\x1b[32mfailed to resolve path '/home/someone/projects/example/target/missing.txt'\x1b[0m",
        30,
    );
    let rows = plain(&long);
    assert!(rows.len() >= 2, "the row wraps: {rows:?}");
    assert!(rows.iter().all(|row| display_width(row) <= 30), "{rows:?}");
    assert!(
        rows.concat().contains("missing.txt"),
        "nothing is lost at the edge: {rows:?}"
    );
    assert!(
        long.iter().all(|line| line
            .spans
            .iter()
            .all(|span| span.style.fg == Some(Color::Green))),
        "every row keeps the style: {long:?}"
    );
}

/// A listing's row wraps under the column the break falls in, a row with no column under its
/// own indentation, and a hang that would leave too little room under the indentation.
#[test]
fn a_listing_row_wraps_under_its_own_column() {
    let wrapped = |text: &str, width: usize| {
        plain(&wrap_listing_line(
            &Line::from(Span::styled(
                text.to_string(),
                Style::default().fg(Color::Red),
            )),
            width,
        ))
    };
    let row = "  /approvals [on|off]  Pick or set whether calls above the level are asked about";
    assert_eq!(wrapped(row, 50), vec![
        "  /approvals [on|off]  Pick or set whether calls",
        "                       above the level are asked",
        "                       about",
    ]);
    assert_eq!(
        wrapped("  a row of prose with no columns in it at all", 20),
        vec!["  a row of prose", "  with no columns in", "  it at all"]
    );
    assert_eq!(wrapped(row, 30), vec![
        "  /approvals [on|off]  Pick or",
        "  set whether calls above the",
        "  level are asked about",
    ]);
    let styled = wrap_listing_line(
        &Line::from(Span::styled(row, Style::default().fg(Color::Red))),
        50,
    );
    assert!(
        styled
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.content.trim().is_empty() || span.style.fg == Some(Color::Red)),
        "the words keep their style: {styled:?}"
    );
}

/// A preview is the opening of a result: its first block up to three rows, then the count
/// of the rest, trailer included. A result with no blank line and few rows shows whole.
#[test]
fn a_preview_is_the_first_block_and_a_count_of_the_rest() {
    let rows = |texts: &[&str]| -> Vec<Line<'static>> {
        texts
            .iter()
            .map(|text| Line::from(text.to_string()))
            .collect()
    };
    let listing = plain(&preview_rows(
        rows(&[
            "ID        Status",
            "dca8209a  completed",
            "",
            "A finished task's full result is delivered to you on its own.",
        ]),
        PREVIEW_ROWS,
    ));
    assert_eq!(
        listing,
        vec!["ID        Status", "dca8209a  completed", "… +2 lines"],
        "the trailer after the blank is counted, not shown"
    );
    let long: Vec<Line<'static>> = (1..=9).map(|n| Line::from(format!("line {n}"))).collect();
    assert_eq!(plain(&preview_rows(long, PREVIEW_ROWS)), vec![
        "line 1",
        "line 2",
        "line 3",
        "… +6 lines"
    ]);
    assert_eq!(
        plain(&preview_rows(rows(&["one", "two", "three"]), PREVIEW_ROWS)),
        vec!["one", "two", "three"],
        "three rows show whole"
    );
    assert_eq!(
        plain(&preview_rows(
            rows(&["one", "two", "three", "four"]),
            PREVIEW_ROWS
        )),
        vec!["one", "two", "three", "four"],
        "a single row past the opening shows rather than taking a row to count"
    );
    assert!(
        !plain(&preview_rows(rows(&["a", "", "b"]), PREVIEW_ROWS))
            .iter()
            .any(String::is_empty),
        "a preview never holds a blank row"
    );
    assert_eq!(
        plain(&preview_rows(
            rows(&["", " ", "after", "", "rest"]),
            PREVIEW_ROWS
        )),
        vec!["after", "… +2 lines"],
        "blank rows ahead of the result are not its first block"
    );
}

/// The thinking row shows the block's first words once it has ended, and its last line while
/// it still streams.
#[test]
fn the_thinking_row_shows_the_opening_after_and_the_latest_line_during() {
    let text = "First thought here.\n\nSecond thought, still going";
    let ended = plain(&[thinking_row(text, None, false, 80)]);
    assert_eq!(ended, vec![
        "• Thinking · First thought here. Second thought, still going"
    ]);
    let streaming = plain(&[thinking_row(text, None, true, 80)]);
    assert_eq!(streaming, vec!["• Thinking · Second thought, still going"]);
    let counted = plain(&[thinking_row("", Some(820), true, 80)]);
    assert_eq!(counted, vec!["• Thinking · 820 tokens"]);
}

/// A tool row is the name in the accent, then the summary as the caller styled it; an MCP
/// tool's server prefix is dimmed and its own name keeps the accent.
#[test]
fn a_tool_row_is_the_name_and_its_summary() {
    let summary = vec![Span::styled(
        "notes.txt".to_string(),
        Style::default().fg(Color::Gray),
    )];
    let row = tool_row("file_read", summary, Vec::new(), 80);
    assert_eq!(plain(std::slice::from_ref(&row)), vec![
        "• file_read notes.txt"
    ]);
    assert_eq!(
        row.spans[1].style.fg,
        Some(ACCENT),
        "the name takes the accent"
    );
    assert_eq!(row.spans[3].style.fg, Some(Color::Gray));
    assert_eq!(
        plain(&[tool_row("schedule_list", Vec::new(), Vec::new(), 80)]),
        vec!["• schedule_list"]
    );
    let mcp = tool_row("mcp__exa__web_search_exa", Vec::new(), Vec::new(), 80);
    assert_eq!(plain(std::slice::from_ref(&mcp)), vec![
        "• mcp__exa__web_search_exa"
    ]);
    assert_eq!(
        (mcp.spans[1].content.as_ref(), mcp.spans[1].style.fg),
        ("mcp__exa__", Some(Color::DarkGray)),
        "the server prefix is dimmed: {mcp:?}"
    );
    assert_eq!(
        (mcp.spans[2].content.as_ref(), mcp.spans[2].style.fg),
        ("web_search_exa", Some(ACCENT))
    );
}

/// A command on a tool row is its first line highlighted as code and, when it does not fit,
/// cut at the edge with the tag still whole after it; expanded, it is a block of its own,
/// wrapped whole.
#[test]
fn a_shell_command_is_highlighted_on_the_row_and_whole_under_it() {
    let command = "seq 1 5000 | grep -o 'survived' | sort | uniq -c | head -1";
    let first = command_lines(command, "bash", 1, 48).remove(0).spans;
    let row = tool_row("shell_execute", first, failure_tag(Some(2)), 48);
    let text = plain(std::slice::from_ref(&row)).remove(0);
    assert!(text.starts_with("• shell_execute seq 1 5000"), "{text:?}");
    assert!(
        text.ends_with("…  exit 2"),
        "cut at the edge, the tag after it: {text:?}"
    );
    assert_eq!(text.matches('…').count(), 1, "{text:?}");
    assert!(display_width(&text) <= 48, "{text:?}");
    assert!(
        row.spans
            .iter()
            .any(|span| span.content == "|" && span.style.fg == Some(Color::Indexed(4))),
        "the command is highlighted as code: {row:?}"
    );
    assert_eq!(
        row.spans.last().map(|span| span.style.fg),
        Some(Some(Color::Red)),
        "the exit is red: {row:?}"
    );

    let rows = command_rows(command, "bash", 30);
    let shown = plain(&rows);
    assert!(shown[0].starts_with("seq 1 5000"), "{shown:?}");
    assert!(shown.len() > 1, "{shown:?}");
    assert!(
        shown.iter().all(|row| display_width(row) <= 30),
        "{shown:?}"
    );
    let joined = shown.join(" ");
    assert!(
        joined.contains("uniq -c | head -1"),
        "nothing is cut: {shown:?}"
    );
    let shown = plain(&command_lines(
        "first line\nsecond\nthird\nfourth",
        "bash",
        2,
        3,
    ));
    assert_eq!(
        shown,
        vec!["firs", "seco"],
        "only the lines asked for are highlighted, each cut to a column past the width"
    );
    let quoted = "echo \"a string that runs past the edge\" ; ls\nls -la";
    let style_of_second = |columns| -> Vec<Style> {
        command_lines(quoted, "bash", 2, columns)
            .remove(1)
            .spans
            .iter()
            .map(|span| span.style)
            .collect()
    };
    assert_eq!(
        style_of_second(10),
        style_of_second(usize::MAX),
        "a line under one cut inside a string reads as it does under the whole line"
    );
    let dimmed = dim_front(
        command_lines("cd /w && ls", "bash", 1, 40).remove(0).spans,
        9,
    );
    let gray_part: String = dimmed
        .iter()
        .filter(|span| span.style.fg == Some(Color::DarkGray))
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(
        gray_part, "cd /w && ",
        "what the front holds is dimmed and nothing after it: {dimmed:?}"
    );
}

/// A row cut at the edge keeps its styles up to the cut and ends in the marker; plain text
/// is cut the same way, and a thinking preview too long for its row ends in the one marker.
#[test]
fn a_cut_row_keeps_its_styles_and_ends_in_the_marker() {
    let line = Line::from(vec![
        Span::styled("abc".to_string(), Style::default().fg(Color::Red)),
        Span::raw("defghij".to_string()),
    ]);
    let cut = cut_line(line.clone(), 6);
    assert_eq!(plain(std::slice::from_ref(&cut)), vec!["abcde…"]);
    assert_eq!(cut.spans[0].style.fg, Some(Color::Red));
    assert_eq!(plain(std::slice::from_ref(&cut_line(line, 10))), vec![
        "abcdefghij"
    ]);
    assert_eq!(cut_text("abcdefghij", 6), "abcde…");
    assert_eq!(cut_text("abc", 6), "abc");
    let long = "The user wants **everything** explained at length, so I will go on for a while.";
    let row = plain(&[thinking_row(long, None, false, 40)]).remove(0);
    assert!(row.ends_with('…') && !row.contains("..."), "{row:?}");
    assert!(display_width(&row) <= 40, "{row:?}");
}

/// The rows under a call hang as one tree: the program's first row behind `$`, the rest of
/// the arguments on the bar, the result on the elbow; with no result the last argument takes
/// the elbow.
#[test]
fn the_rows_under_a_call_hang_as_one_tree() {
    let row = |text: &str| Line::from(text.to_string());
    let shown = plain(&tree_rows(
        vec![row("seq 1 | head"), row("-n 1"), row("timeout: 30")],
        true,
        vec![row("1"), row("done")],
    ));
    assert_eq!(shown, vec![
        "  $ seq 1 | head",
        "  │ -n 1",
        "  │ timeout: 30",
        "  └ 1",
        "    done",
    ]);
    let ended = plain(&tree_rows(
        vec![row("path: notes.txt"), row("mode: read")],
        false,
        Vec::new(),
    ));
    assert_eq!(ended, vec!["  │ path: notes.txt", "  └ mode: read"]);
    assert_eq!(
        plain(&tree_rows(Vec::new(), false, vec![row("alpha")])),
        vec!["  └ alpha"]
    );
}

/// A row on a shade is shaded to the edge, and what is dimmed in the terminal's dark gray on
/// it is drawn in a gray the shade does not swallow.
#[test]
fn a_shaded_row_reaches_the_edge_in_a_gray_its_shade_does_not_swallow() {
    let row = shaded_row(
        Line::from(vec![
            Span::styled("• ".to_string(), gray()),
            Span::styled("ls".to_string(), Style::default().fg(ACCENT)),
        ]),
        RUN_BACKGROUND,
        20,
    );
    let text: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
    assert_eq!(display_width(&text), 20, "{row:?}");
    assert!(
        row.spans
            .iter()
            .all(|span| span.style.bg == Some(RUN_BACKGROUND)),
        "{row:?}"
    );
    assert_eq!(row.spans[0].style.fg, Some(DIM_ON_SHADE));
    assert_eq!(
        row.spans[1].style.fg,
        Some(ACCENT),
        "a color of its own stays"
    );
    // A program's colored output ends each run with a reset, which is no background.
    let reset = Style::reset();
    let after_reset = shaded_row(
        Line::from(Span::styled("plain".to_string(), reset)),
        RUN_BACKGROUND,
        20,
    );
    assert_eq!(after_reset.spans[0].style.bg, Some(RUN_BACKGROUND));
    assert!(
        is_blank(&Line::from(Span::styled("  ".to_string(), reset))),
        "spaces after a reset are a blank line"
    );
    let picked = shaded_row(
        Line::from("step").patch_style(Style::default().add_modifier(Modifier::REVERSED)),
        RUN_BACKGROUND,
        20,
    );
    assert!(
        picked.style.add_modifier.contains(Modifier::REVERSED),
        "the line's own style, a cursor's, stays: {picked:?}"
    );
    let palette_gray = shaded_row(
        Line::from(Span::styled("dim", Style::default().fg(Color::Indexed(8)))),
        RUN_BACKGROUND,
        20,
    );
    assert_eq!(
        palette_gray.spans[0].style.fg,
        Some(DIM_ON_SHADE),
        "a program's `38;5;8` is the same gray"
    );
    let emoji = shaded_row(Line::from("ok 👍🏽 👨‍👩‍👧"), RUN_BACKGROUND, 20);
    assert_eq!(
        emoji.spans.iter().map(Span::width).sum::<usize>(),
        20,
        "the shade reaches the edge as the frame measures the row: {emoji:?}"
    );
    let tinted = cut_line(
        shaded_row(Line::from("x".repeat(30)), ADDED_BACKGROUND, 30),
        10,
    );
    assert_eq!(
        tinted.spans.last().and_then(|span| span.style.bg),
        Some(ADDED_BACKGROUND),
        "the ellipsis of a cut row keeps its tint: {tinted:?}"
    );
}

/// A program's reset is kept as no style at all, so it undoes neither a shade nor the
/// cursor's reversal laid over its row.
#[test]
fn a_program_s_reset_is_no_style() {
    let rows = ansi_lines("\x1b[31mred\x1b[0m plain", 40);
    let plain = rows[0]
        .spans
        .iter()
        .find(|span| span.content.contains("plain"))
        .expect("the plain part");
    assert_eq!(plain.style, Style::default(), "{rows:?}");
}

/// A collapsed change shows its first rows and counts the lines past them, the record's
/// left-out lines among them and the marks between hunks not; the rows shown never end on a
/// mark, and a single line past them is shown rather than counted.
#[test]
fn a_collapsed_change_counts_lines_not_marks() {
    let old: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    let new = old
        .replace("line 2\n", "LINE 2\n")
        .replace("line 19\n", "LINE 19\n");
    let change = meka_base::conversation::Change::between(Some(&old), Some(&new));
    assert_eq!(change.hunks.len(), 2);
    let rows = plain(&change_preview(&change, 40, 4));
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert!(
        !rows[3].ends_with('…'),
        "no mark ends the rows shown: {rows:?}"
    );
    assert_eq!(rows[4], "… +4 lines", "the mark is not a line: {rows:?}");
    let whole = plain(&change_preview(&change, 40, 8));
    assert_eq!(
        whole.len(),
        9,
        "a single line past the rows is shown: {whole:?}"
    );
    let at_the_mark = plain(&change_preview(&change, 40, 5));
    assert_eq!(
        at_the_mark.len(),
        5,
        "the rows shown stop short of the mark that would end them: {at_the_mark:?}"
    );
    assert_eq!(at_the_mark[4], "… +4 lines");
}

/// A change draws as a diff: the line before, the line taken out on a red tint with its old
/// number, the line put in on a green one with its new number, each tint across the width with
/// the number and sign in its light shade and the text in white, the line after untinted; two
/// changes apart from each other are two hunks set off by `…`; a file the call created is
/// additions alone.
#[test]
fn a_change_draws_as_a_numbered_diff() {
    use meka_base::conversation::Change;
    let old = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
    let new = "one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\nnine\nTEN\nELEVEN\n";
    let change = Change::between(Some(old), Some(new));
    assert_eq!((change.added, change.removed), (3, 2));
    let rows = change_rows(&change, 40);
    assert_eq!(plain(&rows), vec![
        " 1   one",
        " 2 - two",
        " 2 + TWO",
        " 3   three",
        "   …",
        " 9   nine",
        "10 - ten",
        "10 + TEN",
        "11 + ELEVEN",
    ]);
    let tinted = |row: &Line<'static>, tint: Color, mark: Color| {
        let [lead, text, rest] = row.spans.as_slice() else {
            panic!("a lead, the text and the tint's run to the width: {row:?}");
        };
        assert_eq!(
            row.spans
                .iter()
                .map(|span| display_width(&span.content))
                .sum::<usize>(),
            40,
            "{row:?}"
        );
        assert!(
            row.spans.iter().all(|span| span.style.bg == Some(tint)),
            "{row:?}"
        );
        assert_eq!(lead.style.fg, Some(mark), "{row:?}");
        assert_eq!(text.style.fg, Some(WHITE), "{row:?}");
        assert!(rest.content.trim().is_empty(), "{row:?}");
    };
    tinted(&rows[1], REMOVED_BACKGROUND, REMOVED_MARK);
    tinted(&rows[2], ADDED_BACKGROUND, ADDED_MARK);
    assert!(
        rows[0].spans.iter().all(|span| span.style.bg.is_none()),
        "a kept line is not tinted: {:?}",
        rows[0]
    );
    let created = Change::between(None, Some("a\nb\n"));
    assert_eq!((created.added, created.removed), (2, 0));
    assert_eq!(plain(&change_rows(&created, 40)), vec!["1 + a", "2 + b"]);
    let row = tool_row(
        "file_edit",
        vec![Span::raw("hello.py".to_string())],
        change_tag(&created),
        80,
    );
    assert_eq!(plain(std::slice::from_ref(&row)), vec![
        "• file_edit hello.py  +2 -0"
    ]);
}

/// The checklist draws its items under the connector without their ids, the one in progress
/// marked out from the rest.
#[test]
fn the_checklist_rows_mark_the_item_in_progress() {
    use meka_base::checklist::{ChecklistItem, ChecklistStatus};
    let items = vec![
        ChecklistItem {
            id: 1,
            text: "Review the conflict section".into(),
            status: ChecklistStatus::InProgress,
            reason: None,
            task: None,
        },
        ChecklistItem {
            id: 2,
            text: "Ask Sam".into(),
            status: ChecklistStatus::Deferred,
            reason: Some("waiting on Sam".into()),
            task: None,
        },
    ];
    let rows = plain(&checklist_rows(&items, 80));
    assert_eq!(rows, vec![
        "• Checklist",
        "  └ › Review the conflict section",
        "    » Ask Sam (waiting on Sam)",
    ]);
    assert!(checklist_rows(&[], 80).is_empty());
    let narrow = plain(&checklist_rows(&items[..1], 24));
    assert_eq!(
        narrow,
        vec!["• Checklist", "  └ › Review the", "      conflict section"],
        "a long item wraps under its marker rather than being cut: {narrow:?}"
    );
}

/// A cut from the start keeps the tail and marks the cut in the first column, by display
/// width, so a wide character that would straddle the budget goes with the start.
#[test]
fn a_cut_from_the_start_keeps_the_tail() {
    assert_eq!(cut_text_start("~/.config/config", 20), "~/.config/config");
    assert_eq!(cut_text_start("~/.config/config", 12), "…nfig/config");
    assert_eq!(cut_text_start("ab漢字", 3), "…字");
    assert_eq!(cut_text_start("abc", 1), "…");
}

/// A call's row shows the one argument that identifies it: a supplied summary first, else
/// the primary parameter the built-in declares, joined when it is a list, or an MCP tool's
/// first argument that reads as text; a blank summary is no summary.
#[test]
fn a_call_s_summary_is_the_argument_that_identifies_it() {
    let cases: [(&str, serde_json::Value, Option<&str>, Option<&str>); 6] = [
        (
            "memory_search",
            serde_json::json!({"queries": ["window size", "context window"]}),
            None,
            Some("window size, context window"),
        ),
        (
            "file_read",
            serde_json::json!({"path": "/etc/hosts"}),
            None,
            Some("/etc/hosts"),
        ),
        (
            "schedule_cancel",
            serde_json::json!({"id": "7f3a1c22"}),
            None,
            Some("7f3a1c22"),
        ),
        (
            "mcp__ida__decompile",
            serde_json::json!({"address": "0x1400"}),
            None,
            Some("0x1400"),
        ),
        (
            "file_read",
            serde_json::json!({"path": "/etc/hosts"}),
            Some("/resolved/by/the/agent"),
            Some("/resolved/by/the/agent"),
        ),
        ("checklist_read", serde_json::json!({}), Some("   "), None),
    ];
    for (name, input, supplied, expected) in cases {
        assert_eq!(
            tool_summary(name, &input, supplied).as_deref(),
            expected,
            "{name} with {supplied:?}"
        );
    }
}

/// A tool name is model-supplied too, by way of an MCP server: an escape in it never reaches
/// the row, and the row stays one row.
#[test]
fn a_forged_tool_name_cannot_leave_its_row() {
    let forged = "file_read\u{1b}[2J\u{1b}[1;1H";
    let rows = plain(&[tool_row(forged, Vec::new(), Vec::new(), 80)]);
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].contains('\u{1b}'), "{rows:?}");
    assert!(rows[0].contains("file_read"), "{rows:?}");
}
