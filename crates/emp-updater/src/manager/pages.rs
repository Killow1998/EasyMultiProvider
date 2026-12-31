use super::operations::RequestKind;
use super::*;

pub(super) struct ReleasePages {
    url: Url,
    page: usize,
    size: Option<usize>,
}

pub(super) struct ReleasePage {
    pub url: String,
    pub content: Option<ReleasePageContent>,
}

pub(super) struct ReleasePageContent {
    pub bytes: Vec<u8>,
    pub etag: Option<String>,
    pub has_next: bool,
}

pub(super) fn etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.len() <= 1024)
        .map(str::to_owned)
}

impl ReleasePages {
    pub fn new(endpoints: &UpdateEndpoints, page: usize) -> Result<Self> {
        let source = endpoints.release_list();
        let url = Url::parse(source).map_err(|_| UpdateError("invalid_download_url"))?;
        let size = if endpoints.github_latest() {
            Some(32)
        } else {
            url.query_pairs()
                .find(|(key, _)| key == "per_page")
                .and_then(|(_, value)| value.parse().ok())
        };
        Ok(Self { url, page, size })
    }

    fn current_url(&self) -> Url {
        let mut url = self.url.clone();
        if self.page == 1 && self.size.is_none() {
            return url;
        }
        let query = self
            .url
            .query_pairs()
            .filter(|(k, _)| k != "page" && k != "per_page");
        let mut pairs = url.query_pairs_mut();
        pairs.clear().extend_pairs(query);
        if let Some(size) = self.size {
            pairs.append_pair("per_page", &size.to_string());
        }
        if self.page > 1 {
            pairs.append_pair("page", &self.page.to_string());
        }
        drop(pairs);
        url
    }

    fn split_page(&mut self) -> Result<()> {
        let Some(size) = self.size.filter(|&size| size > 1) else {
            return Err(UpdateError("release_too_large"));
        };
        let smaller = if size.is_multiple_of(2) { size / 2 } else { 1 };
        self.page = (self.page - 1) * (size / smaller) + 1;
        self.size = Some(smaller);
        Ok(())
    }

    pub fn read<'a>(
        &mut self,
        manager: &UpdateManager,
        timeout: Duration,
        preflight: bool,
        validator: impl Fn(&str) -> Option<&'a str>,
    ) -> Result<Option<ReleasePage>> {
        loop {
            let diagnose = preflight || manager.0.stop_background.is_some();
            if diagnose {
                manager.stage("check_release");
            }
            let url: String = self.current_url().into();
            let previous = validator(&url);
            let response = manager.get(
                &url,
                "application/vnd.github+json",
                timeout,
                if diagnose {
                    "check_failed"
                } else {
                    "check_release"
                },
                RequestKind::Metadata(previous),
            )?;
            if response.status() == reqwest::StatusCode::NOT_FOUND && self.page == 1 {
                return Ok(None);
            }
            if response.status() == reqwest::StatusCode::NOT_MODIFIED && previous.is_some() {
                self.page += 1;
                return Ok(Some(ReleasePage { url, content: None }));
            }
            if !response.status().is_success() {
                if diagnose {
                    manager.http_error(response.status().as_u16());
                }
                return Err(UpdateError("check_failed"));
            }
            let has_next = response
                .headers()
                .get(reqwest::header::LINK)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|links| {
                    links
                        .split(',')
                        .any(|link| link.trim_end().ends_with("; rel=\"next\""))
                });
            let etag = etag(response.headers());
            let mut bytes = Vec::new();
            response
                .take(MAX_RELEASE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| {
                    if diagnose {
                        manager.io_error("read_release", error)
                    } else {
                        error.into()
                    }
                })?;
            if bytes.len() <= MAX_RELEASE_BYTES {
                self.page += 1;
                return Ok(Some(ReleasePage {
                    url,
                    content: Some(ReleasePageContent {
                        bytes,
                        etag,
                        has_next,
                    }),
                }));
            }
            self.split_page()?;
        }
    }
}
