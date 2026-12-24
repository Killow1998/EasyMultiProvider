use super::observation::Summary;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Write};
use uuid::Uuid;

const MAX_SCREENSHOT: usize = 1_500_000;
const MAX_PIXELS: u32 = 4_000_000;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Category {
    Problem,
    Feature,
    Other,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Page {
    Overview,
    Settings,
    Services,
    Account,
    Modules,
    Calls,
    Statistics,
    Migration,
    Updates,
    Other,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    OpenSettings,
    OpenServices,
    OpenAccount,
    ShowQuota,
    ExpandUsage,
    ChangePeriod,
    OpenModules,
    OpenCalls,
    OpenStatistics,
    OpenMigration,
    CheckUpdates,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) issue: Option<Uuid>,
    pub(super) participation_generation: Option<String>,
    pub(super) category: Category,
    pub(super) page: Page,
    pub(super) viewport: Option<[u16; 2]>,
    #[serde(default)]
    pub(super) steps: Vec<Action>,
    pub(super) note: Option<String>,
    pub(super) email: Option<String>,
    pub(super) screenshot: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Report {
    schema_version: u8,
    category: Category,
    page: Page,
    current_environment: Environment,
    issue: Option<Summary>,
    steps: Vec<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    screenshot: Option<Screenshot>,
}

#[derive(Serialize)]
struct Environment {
    version: &'static str,
    platform: &'static str,
    viewport: Option<[u16; 2]>,
}

#[derive(Serialize)]
struct Screenshot {
    file: &'static str,
    width: u32,
    height: u32,
    bytes: usize,
}

pub(super) struct Draft {
    pub report: Report,
    pub zip: Vec<u8>,
    created: i64,
}

impl Draft {
    pub fn new(input: Input, issue: Option<Summary>, now: i64) -> Result<Self, super::Error> {
        let invalid = super::Error::InvalidReport;
        if input.steps.len() > 6 || input.note.as_ref().is_some_and(|text| text.len() > 4096) {
            return Err(invalid);
        }
        let note = input.note.filter(|text| !text.trim().is_empty());
        let email = input
            .email
            .as_deref()
            .map(str::trim)
            .filter(|email| !email.is_empty());
        if email.is_some_and(|email| {
            email.len() > 254
                || email.contains(char::is_whitespace)
                || !email.split_once('@').is_some_and(|(user, domain)| {
                    !user.is_empty() && domain.contains('.') && !domain.contains('@')
                })
        }) {
            return Err(invalid);
        }
        let screenshot = input.screenshot.as_deref().map(screenshot).transpose()?;
        let report = Report {
            schema_version: 1,
            category: input.category,
            page: input.page,
            current_environment: Environment {
                version: crate::VERSION,
                platform: std::env::consts::OS,
                viewport: input.viewport,
            },
            issue,
            steps: input.steps,
            note,
            email: email.map(str::to_owned),
            screenshot: screenshot.as_ref().map(|(info, _)| Screenshot {
                file: info.file,
                width: info.width,
                height: info.height,
                bytes: info.bytes,
            }),
        };
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        archive
            .start_file("report.json", options)
            .map_err(|_| invalid)?;
        serde_json::to_writer_pretty(&mut archive, &report).map_err(|_| invalid)?;
        if let Some((info, bytes)) = screenshot {
            archive
                .start_file(info.file, options)
                .map_err(|_| invalid)?;
            archive.write_all(&bytes).map_err(|_| invalid)?;
        }
        let zip = archive.finish().map_err(|_| invalid)?.into_inner();
        Ok(Self {
            report,
            zip,
            created: now,
        })
    }

    pub fn expired(&self, now: i64) -> bool {
        now.saturating_sub(self.created) >= 60 * 60
    }

    pub fn public_markdown(&self, chinese: bool) -> String {
        let category = match (chinese, self.report.category) {
            (true, Category::Problem) => "故障",
            (true, Category::Feature) => "功能建议",
            (true, Category::Other) => "其他",
            (false, Category::Problem) => "Problem",
            (false, Category::Feature) => "Feature request",
            (false, Category::Other) => "Other",
        };
        let mut public = if chinese {
            format!(
                "## {category}\n\nEMP 版本：{}\n\n",
                self.report.current_environment.version
            )
        } else {
            format!(
                "## {category}\n\nEMP version: {}\n\n",
                self.report.current_environment.version
            )
        };
        if let Some(issue) = &self.report.issue {
            public.push_str(&issue.public_markdown(chinese));
        }
        public
    }
}

fn screenshot(encoded: &str) -> Result<(Screenshot, Vec<u8>), super::Error> {
    let invalid = super::Error::InvalidScreenshot;
    if encoded.len() > MAX_SCREENSHOT.div_ceil(3) * 4 {
        return Err(invalid);
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid)?;
    if bytes.len() > MAX_SCREENSHOT {
        return Err(invalid);
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|_| invalid)?;
    let info = reader.info();
    if info.animation_control.is_some() || info.width.saturating_mul(info.height) > MAX_PIXELS {
        return Err(invalid);
    }
    let mut pixels = vec![0; reader.output_buffer_size().ok_or(invalid)?];
    let output = reader.next_frame(&mut pixels).map_err(|_| invalid)?;
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, output.width, output.height);
        encoder.set_color(output.color_type);
        encoder.set_depth(output.bit_depth);
        let mut writer = encoder.write_header().map_err(|_| invalid)?;
        writer
            .write_image_data(&pixels[..output.buffer_size()])
            .map_err(|_| invalid)?;
        writer.finish().map_err(|_| invalid)?;
    }
    if bytes.len() > MAX_SCREENSHOT {
        return Err(invalid);
    }
    Ok((
        Screenshot {
            file: "screenshot.png",
            width: output.width,
            height: output.height,
            bytes: bytes.len(),
        },
        bytes,
    ))
}
