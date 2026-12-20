//! Command-line arguments: files to open, plus `-page` and `-zoom`.
//!
//! The same parser reads a second launch's arguments when they are handed to the
//! window that is already running, so both paths behave identically.

use std::path::PathBuf;

/// How the zoom was asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Zoom {
    /// A percentage, where 100 is actual size (as the toolbar shows).
    Percent(f32),
    FitWidth,
    FitPage,
    Actual,
}

/// Where and how to show a file once it is open.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct View {
    /// One-based page number.
    pub page: Option<usize>,
    pub zoom: Option<Zoom>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub files: Vec<PathBuf>,
    pub view: View,
}

fn parse_zoom(text: &str) -> Option<Zoom> {
    match text.to_ascii_lowercase().as_str() {
        "fit-width" | "fitwidth" | "width" => Some(Zoom::FitWidth),
        "fit-page" | "fitpage" | "page" => Some(Zoom::FitPage),
        "actual" | "actual-size" => Some(Zoom::Actual),
        other => {
            let n: f32 = other.trim_end_matches('%').parse().ok()?;
            (n.is_finite() && n > 0.0).then(|| Zoom::Percent(n.clamp(10.0, 800.0)))
        }
    }
}

impl Args {
    /// The arguments as one message for a window that is already running: one per line,
    /// with files made absolute (this launch's folder means nothing to that window).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn to_message(&self) -> String {
        let mut lines: Vec<String> = self
            .files
            .iter()
            .map(|f| {
                std::path::absolute(f)
                    .unwrap_or_else(|_| f.clone())
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        if let Some(page) = self.view.page {
            lines.push(format!("-page={page}"));
        }
        if let Some(zoom) = self.view.zoom {
            lines.push(match zoom {
                Zoom::Percent(p) => format!("-zoom={p}"),
                Zoom::FitWidth => "-zoom=fit-width".into(),
                Zoom::FitPage => "-zoom=fit-page".into(),
                Zoom::Actual => "-zoom=actual".into(),
            });
        }
        lines.join("\n")
    }
}

/// Reads the arguments after the program name. Anything starting with `-` that isn't
/// understood is ignored rather than mistaken for a file.
pub fn parse<I, S>(args: I) -> Args
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut out = Args::default();
    let mut args = args.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        let Some(flag) = text.strip_prefix('-') else {
            out.files.push(PathBuf::from(arg));
            continue;
        };
        let flag = flag.trim_start_matches('-');
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (flag, None),
        };
        let wants_value = matches!(name, "page" | "p" | "zoom" | "z");
        if !wants_value {
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None => match args.next() {
                Some(v) => v.to_string_lossy().into_owned(),
                None => break,
            },
        };
        match name {
            "page" | "p" => out.view.page = value.trim().parse().ok().filter(|&n| n >= 1),
            _ => out.view.zoom = parse_zoom(value.trim()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_options_are_separated() {
        let a = parse(["a.pdf", "-page", "5", "-zoom", "150%", "b.pdf"]);
        assert_eq!(a.files, [PathBuf::from("a.pdf"), PathBuf::from("b.pdf")]);
        assert_eq!(a.view.page, Some(5));
        assert_eq!(a.view.zoom, Some(Zoom::Percent(150.0)));
    }

    #[test]
    fn options_accept_several_spellings() {
        assert_eq!(parse(["--page=3"]).view.page, Some(3));
        assert_eq!(parse(["-p", "7"]).view.page, Some(7));
        assert_eq!(parse(["-zoom=fit-width"]).view.zoom, Some(Zoom::FitWidth));
        assert_eq!(parse(["-z", "Fit-Page"]).view.zoom, Some(Zoom::FitPage));
        assert_eq!(parse(["-zoom", "actual"]).view.zoom, Some(Zoom::Actual));
    }

    #[test]
    fn a_message_for_another_window_reads_back_the_same() {
        let a = parse(["x.pdf", "-page", "4", "-zoom", "fit-page"]);
        let back = parse(a.to_message().split('\n'));
        assert_eq!(back.view, a.view);
        assert_eq!(back.files.len(), 1);
        assert!(back.files[0].is_absolute());
        assert!(back.files[0].ends_with("x.pdf"));
        assert_eq!(parse(Vec::<String>::new()).to_message(), "");
        let z = parse(["-zoom", "125"]);
        assert_eq!(parse(z.to_message().split('\n')).view, z.view);
    }

    #[test]
    fn nonsense_is_ignored_not_opened() {
        let a = parse([
            "-page",
            "0",
            "-zoom",
            "huge",
            "-frobnicate",
            "x.pdf",
            "-page",
        ]);
        assert_eq!(a.files, [PathBuf::from("x.pdf")]);
        assert_eq!(a.view, View::default());
        assert_eq!(parse(["-zoom", "5"]).view.zoom, Some(Zoom::Percent(10.0)));
        assert_eq!(
            parse(["-zoom", "9000"]).view.zoom,
            Some(Zoom::Percent(800.0))
        );
        assert_eq!(parse(["-zoom", "-3"]).view.zoom, None);
        assert_eq!(parse(Vec::<String>::new()), Args::default());
    }
}
