use super::{Api, Probe, Resource, Source, private};
use crate::{services::manifest::ShareableLink, tui::install::ShareUrl};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) struct Plan {
    config: ShareableLink,
    marker: String,
    current: Option<Link>,
    replace: bool,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Link {
    access_token_id: String,
    title: Option<String>,
    expires_at: Option<i64>,
    session_length: i64,
}

impl Link {
    fn matches(&self, config: &ShareableLink) -> bool {
        self.title.as_deref() == Some(&config.title)
            && match config.valid_for_seconds {
                None => self.expires_at.is_none(),
                Some(seconds) => self.expires_at.is_some() && self.session_length == seconds * 1000,
            }
    }

    fn expiry(&self) -> String {
        self.expires_at.map_or_else(
            || "never expires".into(),
            |millis| {
                OffsetDateTime::from_unix_timestamp(millis.div_euclid(1000))
                    .ok()
                    .and_then(|time| time.format(&Rfc3339).ok())
                    .map_or_else(
                        || format!("expires at Unix ms {millis}"),
                        |date| format!("expires {date}"),
                    )
            },
        )
    }
}

impl Plan {
    pub(super) fn review(
        api: &Api<'_>,
        source: &Source,
        domain: &str,
        resource: Option<&Resource>,
        config: &ShareableLink,
        replace: bool,
    ) -> Result<Self, String> {
        // The Pangolin description identifies ownership independently of a
        // mutable title and of any one desktop's local files.
        let marker = private::identifier("share", &api.ctx.organization, source, domain);
        let current = if let Some(resource) = resource {
            verify_resource(api, resource.id, domain)?;
            find(api, resource.id, &marker)?
        } else {
            None
        };
        let replace = current.as_ref().is_some_and(|link| replace || !link.matches(config));
        Ok(Self {
            config: config.clone(),
            marker,
            current,
            replace,
        })
    }

    pub(super) fn changes(&self) -> bool {
        self.current.is_none() || self.replace
    }

    pub(super) fn summary(&self) -> String {
        let title = &self.config.title;
        if let Some(link) = &self.current
            && !self.replace
        {
            return format!(
                "Shareable Link {title}: KEEP ({}). Use Replace for a new URL.",
                link.expiry()
            );
        }
        let expiry = self.config.valid_for_seconds.map_or_else(
            || "never expires".to_owned(),
            |seconds| format!("valid for {seconds} s"),
        );
        if self.replace {
            format!("Shareable Link {title}: REVOKE and REPLACE ({expiry})")
        } else {
            format!("Shareable Link {title}: CREATE ({expiry})")
        }
    }

    pub(super) fn apply(
        &self,
        api: &Api<'_>,
        resource: u64,
        domain: &str,
    ) -> Result<(String, Option<ShareUrl>), String> {
        verify_resource(api, resource, domain)?;
        let current = find(api, resource, &self.marker)?;
        if current != self.current {
            return Err("The managed Pangolin Shareable Link changed since review; review again.".into());
        }
        if let Some(link) = current {
            if !self.replace {
                return Ok((
                    format!(
                        "Shareable Link {} kept ({}). Its URL is available only at creation. Use Replace to generate a new URL.",
                        self.config.title,
                        link.expiry()
                    ),
                    None,
                ));
            }
            api.mutate("DELETE", &format!("/v1/access-token/{}", link.access_token_id), &json!({}))
                .map_err(|_| {
                    "Pangolin did not confirm revocation of the Shareable Link. Check deleteAcessToken in Step 7 and review again."
                })?;
        }

        let mut body = json!({"title": self.config.title, "description": self.marker});
        if let Some(seconds) = self.config.valid_for_seconds {
            body["validForSeconds"] = json!(seconds);
        }
        let (status, response) = api
            .client()
            .request(
                "POST",
                &format!("/v1/public-resource/{resource}/access-token"),
                Some(&body.to_string()),
                Probe::Organization,
            )
            .map_err(|_| "Shareable Link creation outcome is unknown; review again before retrying.")?;
        if status == 403 {
            return Err(
                "The HomeStack key cannot create Pangolin Shareable Links. Check generateAccessToken in Step 7.".into(),
            );
        }
        if status != 200 {
            return Err(format!(
                "Pangolin Shareable Link creation returned HTTP {status}; review again."
            ));
        }
        let created: CreatedLink<'_> = serde_json::from_slice(&response)
            .map_err(|_| "Pangolin returned an unexpected Shareable Link response; review again.")?;
        if !created.success
            || created.error
            || created.data.resource_id != resource
            || created.data.org_id != api.ctx.organization
            || created.data.description != self.marker
            || !created.data.link.matches(&self.config)
            || !valid_token(created.data.access_token)
        {
            return Err("Pangolin returned unexpected Shareable Link details; review again.".into());
        }
        // Match the Pangolin dashboard's native /s/<token> URL.
        let url = ShareUrl::new(format!("{}/s/{}", api.ctx.url, created.data.access_token));
        Ok((
            format!(
                "Shareable Link {} created ({}).",
                self.config.title,
                created.data.link.expiry()
            ),
            Some(url),
        ))
    }
}

#[derive(Deserialize)]
struct CreatedLink<'a> {
    success: bool,
    error: bool,
    #[serde(borrow)]
    data: CreatedData<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedData<'a> {
    #[serde(flatten)]
    link: Link,
    resource_id: u64,
    org_id: String,
    description: String,
    access_token: &'a str,
}

fn verify_resource(api: &Api<'_>, resource: u64, domain: &str) -> Result<(), String> {
    let row = api.get(&format!("/v1/resource/{resource}"))?;
    if row["orgId"] != api.ctx.organization
        || row["ssl"] != true
        || !api.resource(&row).is_ok_and(|r| r.id == resource && r.domain == domain)
    {
        return Err("Shareable Links require the selected enabled Pangolin public HTTPS resource.".into());
    }
    Ok(())
}

fn find(api: &Api<'_>, resource: u64, marker: &str) -> Result<Option<Link>, String> {
    let rows = api
        .client()
        .collection(
            &format!("/v1/public-resource/{resource}/access-tokens"),
            "accessTokens",
            Probe::Organization,
        )
        .map_err(|problem| {
            format!(
                "Cannot list Pangolin Shareable Links. Check listAccessTokens in Step 7. {}",
                problem.message()
            )
        })?;
    let mut managed = rows
        .into_iter()
        .filter(|row| row.get("description").and_then(Value::as_str) == Some(marker));
    let Some(row) = managed.next() else {
        return Ok(None);
    };
    if managed.next().is_some() {
        return Err("Multiple managed Pangolin Shareable Links exist for this resource. Resolve them in Pangolin and review again.".into());
    }
    let row = Value::Object(row);
    if row["resourceId"] != resource || row["orgId"] != api.ctx.organization {
        return Err("Pangolin returned a managed Shareable Link for a different resource.".into());
    }
    let link: Link = serde_json::from_value(row).map_err(|_| "Unexpected Pangolin Shareable Link metadata.")?;
    if !valid_token(&link.access_token_id) {
        return Err("Pangolin returned an invalid Shareable Link ID.".into());
    }
    Ok(Some(link))
}

fn valid_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}
