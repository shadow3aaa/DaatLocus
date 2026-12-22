//! Read-only Git smart HTTP. libgit2 handles packets and packs, ureq handles TLS.
use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use git2::{
    Error, Remote,
    transport::{Service, SmartSubtransport, SmartSubtransportStream, Transport},
};
use std::{
    cell::RefCell,
    io::{self, Read, Write},
    sync::Mutex,
    time::Duration,
};
use ureq::http::{HeaderValue, header};

#[derive(Clone)]
struct Http {
    url: String,
    auth: HeaderValue,
    agent: ureq::Agent,
}

thread_local! {
    static ACTIVE: RefCell<Option<Http>> = const { RefCell::new(None) };
}

pub(super) fn with_remote<T>(
    url: &str,
    auth: &HeaderValue,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // git2's transport registry invokes the factory through a shared raw payload.
    // Keep these calls serialized, and keep the account scoped to the calling thread.
    static CLONE: Mutex<()> = Mutex::new(());
    let _lock = CLONE
        .lock()
        .map_err(|_| anyhow::anyhow!("GitHub clone is unavailable"))?;
    let token = auth
        .to_str()?
        .strip_prefix("Bearer ")
        .context("GitHub account is unavailable")?;
    let mut auth = HeaderValue::from_str(&format!(
        "Basic {}",
        STANDARD.encode(format!("{token}:x-oauth-basic"))
    ))?;
    auth.set_sensitive(true);
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    ACTIVE.set(Some(Http {
        url: url.to_owned(),
        auth,
        agent,
    }));
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            ACTIVE.set(None);
        }
    }
    let _clear = Clear;
    run()
}

pub(super) fn transport<'a>(remote: &'a Remote<'_>) -> Result<Transport<'a>, Error> {
    let http = ACTIVE
        .with_borrow(Clone::clone)
        .ok_or_else(|| Error::from_str("No approved GitHub checkout"))?;
    Transport::smart(remote, true, http)
}

impl SmartSubtransport for Http {
    fn action(
        &self,
        url: &str,
        action: Service,
    ) -> Result<Box<dyn SmartSubtransportStream>, Error> {
        if self.url != url || !matches!(action, Service::UploadPackLs | Service::UploadPack) {
            return Err(Error::from_str("Unexpected GitHub checkout request"));
        }
        Ok(Box::new(Exchange {
            http: self.clone(),
            advertise: action == Service::UploadPackLs,
            request: Vec::new(),
            reply: None,
        }))
    }

    fn close(&self) -> Result<(), Error> {
        Ok(())
    }
}

struct Exchange {
    http: Http,
    advertise: bool,
    request: Vec<u8>,
    reply: Option<ureq::BodyReader<'static>>,
}

impl Write for Exchange {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.advertise || self.reply.is_some() {
            return Err(io::Error::other("Unexpected GitHub upload-pack data"));
        }
        self.request.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Exchange {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.reply.is_none() {
            let Http { url, auth, agent } = &self.http;
            let (reply, content_type) = if self.advertise {
                let mime = "application/x-git-upload-pack-advertisement";
                (
                    agent
                        .get(format!("{url}/info/refs?service=git-upload-pack"))
                        .header(header::AUTHORIZATION, auth)
                        .header(header::ACCEPT, mime)
                        .call(),
                    mime,
                )
            } else {
                let mime = "application/x-git-upload-pack-result";
                (
                    agent
                        .post(format!("{url}/git-upload-pack"))
                        .header(header::AUTHORIZATION, auth)
                        .header(header::ACCEPT, mime)
                        .header(
                            header::CONTENT_TYPE,
                            "application/x-git-upload-pack-request",
                        )
                        .send(std::mem::take(&mut self.request)),
                    mime,
                )
            };
            let reply = reply.map_err(|_| io::Error::other("GitHub upload-pack request failed"))?;
            if reply.status() != 200 || reply.body().mime_type() != Some(content_type) {
                return Err(io::Error::other("Invalid GitHub upload-pack response"));
            }
            self.reply = Some(reply.into_body().into_reader());
        }
        self.reply.as_mut().unwrap().read(bytes)
    }
}
