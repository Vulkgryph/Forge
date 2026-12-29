// SPDX-License-Identifier: Apache-2.0
use anyhow::{Context, Result};

use crate::api::{ApiClient, Message};

/// What Forge calls itself when it fetches a page.
///
/// This used to claim to be Chrome 120 on macOS. Pretending to be a browser is
/// how a scraper gets served, and it is also a lie told to someone else's
/// server — the same objection this project raises elsewhere about identifying
/// as a client you are not. An honest agent identifies itself and takes the
/// answer it gets; `web_search` is disabled by default and does not work in
/// practice anyway, so there is nothing to preserve by pretending.
/// The contact URL is the same convention the crawler follows — see
/// `search::USER_AGENT`. This tool fetches one page at a time rather than
/// crawling, but it is still an unfamiliar name in somebody's logs.
const FORGE_USER_AGENT: &str = concat!(
    "forge-agent/", env!("CARGO_PKG_VERSION"), " (+https://vulkgryph.com/projects/forge/)"
);

/// Marks a page a person opened in a browser and passed to the agent.
///
/// Written when the handover happens and required before anything claims the
/// handover happened. One string, one meaning, both ends of the rail.
pub(crate) const HANDED_OVER: &str = "opened in a browser by the user and handed over";

fn build_http_client() -> reqwest::Client {
    crate::http_client_builder()
        .user_agent(FORGE_USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        // Each hop resolved and judged before it is followed — see the same
        // policy on the crawler's fetcher. A single fetch is browser-shaped
        // and does not consult robots.txt, but "browser-shaped" does not
        // extend to reading the machine it is running on.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            match attempt.url().host_str() {
                Some(host) if forge_search::net::is_routable_public(host) => attempt.follow(),
                _ => attempt.stop(),
            }
        }))
        .build()
        .unwrap_or_else(|_| crate::http_client())
}

/// How much of a page to hand the summariser.
///
/// Not a parameter. It was one, and a real headless run set it to 24,000,
/// 55,000 and 180,000 on consecutive calls with no reason to prefer any of
/// them — a number the caller cannot reason about is a number it fills in
/// arbitrarily.
const MAX_LENGTH: usize = 40_000;

/// What to say when a page was refused by a bot check rather than served.
///
/// Its own function because both paths need it — a refusal arrives as a 4xx
/// with telling headers, and also as a perfectly ordinary 200 with an
/// interstitial in the body.
///
/// The wording matters more than usual. Every other failure here invites
/// another attempt: a 404 might be the wrong address, an empty result might be
/// the wrong words. This one does not, and an agent that treats it as one
/// spends the turn rephrasing a request that cannot succeed. So it says the
/// address is right, that retrying will not help, and what the alternative is.
fn refused(url: &str, vendor: &str, status: Option<u16>) -> String {
    // Queued for a person who might open it. Not a retry and not a bypass —
    // see `tools::refused`.
    super::refused::record(url, vendor);
    let how = match status {
        Some(code) => format!("status {code}"),
        // A 200 carrying an interstitial, which is the case nothing else
        // would have caught.
        None => "status 200, with the bot check in place of the page".to_string(),
    };
    let next = next_step_for_a_refusal();
    format!(
        "Error: {url} was refused by a bot check ({vendor}) rather than served — {how}.\n\
         The address is fine; the access is not. No rewording and no retry reaches a page \
         behind a challenge — the server will serve it to a browser and not to this tool.\n\
         {next}"
    )
}

/// The page as it was already given to us, if it was.
///
/// Checked only when a bot check refuses the fetch, and that order matters: a
/// site that will serve the page should be asked for it, because the live copy
/// is the current one. This is the fallback for a page that cannot be fetched
/// but is nonetheless in hand.
///
/// Which is the point a person makes by clearing a challenge. Once somebody
/// has opened a page, decided to share it, and pressed the button, the content
/// is here and both tools should be able to use it. `web_search` already
/// could, because it reads the index; `web_fetch` went straight to the network
/// and got refused again for a page sitting in the index beside it — so the
/// same work had to be done twice for no reason and the agent concluded the
/// page was unreachable while holding it.
///
/// Nothing is fetched here, so nothing is bypassed. No cookie is replayed, no
/// identity is claimed, and no request reaches the site. `robots.txt` governs
/// what a crawler may go and take; it does not govern what a person chose to
/// read and pass on, which is why this is the one route through a refusal that
/// is honest — and why it needs a human at the start of it.
fn already_provided(index_path: &std::path::Path, url: &str) -> Option<String> {
    let index = forge_search::index::Index::load(index_path).ok()?;
    let id = index.by_url_id(url)?;
    let doc = index.document(id)?;

    // Recorded, not inferred. This used to be "the URL is in the index and the
    // live fetch was challenged", from which it told the user a person had
    // opened the page in a browser and handed it over. A page the crawler took
    // three weeks ago, on a site that has since put Cloudflare in front of it,
    // satisfies both halves and produces that sentence word for word — a claim
    // about a human action that never happened, which the agent then repeats.
    //
    // The handover writes its own attribution, so the claim is now read back
    // from what was stored at the time rather than reconstructed afterwards.
    if doc.attribution != HANDED_OVER {
        return None;
    }

    let text = index.text(id);
    if text.trim().is_empty() {
        return None;
    }
    let title = if doc.title.is_empty() { url.to_string() } else { doc.title.clone() };
    let body: String = text.chars().take(MAX_LENGTH).collect();
    let cut = if text.chars().count() > MAX_LENGTH {
        "\n\n[truncated]"
    } else {
        ""
    };
    Some(format!(
        "{url} is behind a bot check, so it was not fetched — but this page was already \
         opened in a browser by the user and handed over, so here it is from the search \
         index.\n\n# {title}\n\n{body}{cut}\n\n\
         [From the copy the user provided, not a fresh fetch. Other pages on this site are \
         still behind the check; ask the user to open one if you need it.]"
    ))
}

/// What to do about a page this tool cannot have, given what the client can do.
///
/// Split out because the right answer differs and the wrong one wastes a turn.
/// In the IDE the page really can be opened by a person and handed back, and
/// the request has already been raised. In a terminal it cannot: there is
/// nothing to show a page in and nothing to read one back from, so suggesting
/// it sends somebody off to do something impossible while the agent waits for
/// a result that cannot arrive.
fn next_step_for_a_refusal() -> &'static str {
    if super::refused::host_can_browse() {
        "A request to open it has been raised with the user. Carry on with what else you \
         have; if the page arrives it will be added to the search index and you can query \
         it with web_search."
    } else {
        "This client cannot open a browser, so the page is out of reach — asking the user \
         to open it will not get it to you either. Say that the site refused an automated \
         request, name it so they can look themselves if they want to, and answer from what \
         else you have."
    }
}

/// What the index actually holds on the host that was just guessed at.
///
/// Ranked against the caller's own `prompt`, since that says what it wanted
/// rather than what it typed. Three at most: this is a correction to a failed
/// call, not a directory listing, and a wall of URLs is its own kind of
/// unhelpful.
fn suggest_real_urls(index_path: &std::path::Path, asked: &str, prompt: &str) -> String {
    let Ok(wanted) = forge_search::url::Url::parse(asked) else {
        return String::new();
    };
    let Ok(index) = forge_search::index::Index::load(index_path) else {
        return String::new();
    };

    let same_host = |u: &str| {
        forge_search::url::Url::parse(u)
            .map(|p| p.host == wanted.host)
            .unwrap_or(false)
    };
    let held = index.urls().filter(|u| same_host(u)).count();
    if held == 0 {
        return format!(
            "The index has not read {} at all, so there is nothing to check this path \
             against. Call web_search with sites=[\"{}://{}\"] first — it will crawl the \
             site and return real URLs, which is more reliable than guessing a path.",
            wanted.host, wanted.scheme, wanted.host,
        );
    }

    // Best pages on that host for what the caller said it wanted.
    let mut found: Vec<String> = forge_search::rank::search(&index, prompt, 60)
        .into_iter()
        .filter_map(|hit| index.document(hit.doc).map(|d| d.url.clone()))
        .filter(|u| same_host(u) && u != asked)
        .collect();
    found.truncate(3);

    if found.is_empty() {
        return format!(
            "The index holds {held} page(s) from {} but none matching that description. \
             Query them with web_search rather than guessing another path.",
            wanted.host,
        );
    }

    let mut out = format!(
        "The index holds {held} page(s) from {}. These are real URLs on it, closest to \
         what you asked for:\n",
        wanted.host,
    );
    for u in &found {
        out.push_str(&format!("   {u}\n"));
    }
    out.push_str(
        "Fetch one of those, or query the site with web_search. Do not guess another path — \
         a guessed path is the usual reason this call fails.",
    );
    out
}

pub async fn web_fetch(
    args: &serde_json::Value,
    summarizer: Option<(&ApiClient, &str)>,
    index_path: Option<&std::path::Path>,
) -> Result<String> {
    let url = args["url"].as_str().context("Missing 'url' argument")?;
    let prompt = args["prompt"]
        .as_str()
        .context("Missing 'prompt' argument")?;
    let max_length = MAX_LENGTH;

    // The address itself, before anything is sent. The model chooses this
    // URL, and it may have read it on a page it just fetched — so it is not
    // the user's intent by the time it arrives here, whatever it looks like.
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string));
    match host {
        Some(host) if forge_search::net::is_routable_public(&host) => {}
        Some(host) => {
            return Ok(format!(
                "Refused: {host} is not a public address. web_fetch reaches the public \
                 internet only — loopback, private networks and link-local addresses are \
                 not reachable from a tool the model can aim."
            ))
        }
        None => return Ok(format!("Refused: {url} has no host to fetch from.")),
    }

    let client = build_http_client();

    let response = client
        .get(url)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .send()
        .await
        .context("Failed to fetch URL")?;

    let status = response.status();
    // The response headers, so the same challenge detection the crawler uses
    // applies here. Collected before the body is consumed.
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str().ok().map(|v| (k.as_str().to_ascii_lowercase(), v.to_string()))
        })
        .collect();
    let content_type = headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();

    if !status.is_success() {
        // A refusal before a failure: the headers alone identify most
        // challenges, and it is a different thing from the page being gone.
        let probe = forge_search::fetch::Fetched {
            status: status.as_u16(),
            final_url: url.to_string(),
            content_type: content_type.clone(),
            headers: headers.clone(),
            body: String::new(),
        };
        if let Some(vendor) = probe.challenge() {
            // A page somebody already handed over is not refused — it is in
            // hand. See `already_provided`.
            if let Some(held) = index_path.and_then(|p| already_provided(p, url)) {
                return Ok(held);
            }
            return Ok(refused(url, vendor, Some(status.as_u16())));
        }

        let mut out = format!("Error: Request failed with status {}", response.status());
        // A failed fetch is nearly always a guessed path, and the index
        // usually knows the real ones.
        //
        // Measured over five headless runs on one question: 21 of 35
        // `web_fetch` calls returned 404, every one of them a URL the model
        // invented, while every fetch that produced something useful used a
        // URL `web_search` had returned. Two of the guesses even had a space
        // in them. So the most useful thing a failed call can say is what
        // would have worked.
        if let Some(path) = index_path {
            out.push('\n');
            out.push_str(&suggest_real_urls(path, url, prompt));
        }
        return Ok(out);
    }

    let final_url = response.url().to_string();
    let html = response
        .text()
        .await
        .context("Failed to read response body")?;

    // The dangerous case: a challenge served with status 200. Nothing about
    // the status says anything is wrong, so without this the interstitial is
    // summarised as though it were the page — and the answer comes back as
    // "the page asks you to enable JavaScript", which reads like a fact about
    // the site rather than a refusal.
    let served = forge_search::fetch::Fetched {
        status: status.as_u16(),
        final_url: final_url.clone(),
        content_type,
        headers,
        body: html.clone(),
    };
    if let Some(vendor) = served.challenge() {
        if let Some(held) = index_path.and_then(|p| already_provided(p, url)) {
            return Ok(held);
        }
        return Ok(refused(url, vendor, None));
    }

    // Forge's own parser, the same one the crawler uses. This used to be
    // `scraper`, which brought twenty-three crates for one file's worth of
    // tag lookups — and meant `web_fetch` and `web_search` read the same page
    // two different ways, so the two tools could disagree about what it said.
    //
    // Nothing is lost by the swap: the selectors in use were `title`,
    // `article`, `main`, `[role=main]` and `body`, and the skip list and
    // main-content preference now live in `html.rs` where both callers get
    // them.
    let (title, truncated, text_len) = {
        let page = forge_search::html::parse(&html);
        let text_len = page.text.len();
        let truncated: String = page.text.chars().take(max_length).collect();
        (page.title, truncated, text_len)
    };

    // If we have a summarizer, route through LLM
    if let Some((api_client, model_id)) = summarizer {
        let system = "You are a web content extraction assistant. Given a web page's text content \
            and a user's question, provide a focused, accurate answer based only on the \
            page content. Be concise. If the page doesn't contain relevant information, say so.";

        let mut page_context = String::new();
        if !title.is_empty() {
            page_context.push_str(&format!("Page title: {}\n", title));
        }
        page_context.push_str(&format!("URL: {}\n\n", final_url));
        page_context.push_str(&truncated);

        let user_msg = format!(
            "<page_content>\n{}\n</page_content>\n\nQuestion: {}",
            page_context, prompt
        );

        let messages = vec![Message::system(system), Message::user(&user_msg)];
        let empty_tools = vec![];

        match api_client.chat(model_id, &messages, &empty_tools).await {
            Ok(response) => {
                if let Some(choice) = response.choices.first() {
                    if let Some(ref content) = choice.message.content {
                        return Ok(format!(
                            "<web_content source=\"{}\">\n{}</web_content>",
                            final_url, content
                        ));
                    }
                }
                // Fallback if no content in response
                Ok(format!(
                    "<web_content source=\"{}\">\nError: Summarizer returned no content\n\nRaw excerpt:\n{}</web_content>",
                    final_url, &truncated.chars().take(2000).collect::<String>()
                ))
            }
            Err(e) => {
                // Summarizer failed — return raw text as fallback
                let mut output = format!("[Summarizer error: {}]\n\n", e);
                if !title.is_empty() {
                    output.push_str(&format!("Title: {}\n", title));
                }
                output.push_str(&format!("URL: {}\n\n", final_url));
                output.push_str(&truncated);
                Ok(format!(
                    "<web_content source=\"{}\">\n{}</web_content>",
                    final_url, output
                ))
            }
        }
    } else {
        // No summarizer — return raw text (fallback)
        let was_truncated = text_len > max_length;
        let mut output = String::new();
        if !title.is_empty() {
            output.push_str(&format!("Title: {}\n", title));
        }
        output.push_str(&format!("URL: {}\n\n", final_url));
        output.push_str(&truncated);
        if was_truncated {
            output.push_str("\n\n...(truncated)");
        }

        Ok(format!(
            "<web_content source=\"{}\">\n{}</web_content>",
            final_url, output
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Named per test, not per process: tests run in parallel threads of one
    /// process, so a path keyed on the pid alone has two tests deleting each
    /// other's fixture. Which is exactly what happened.
    fn index_with(name: &str, pages: &[(&str, &str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-fetch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ix = forge_search::index::Index::new();
        for (url, title, body) in pages {
            // Attributed, because this helper stands in for the handover rail:
            // a person opened the page and passed it over. A page that merely
            // got crawled is built with `add` — see the test below.
            ix.add_attributed(url, title, "", body, HANDED_OVER);
        }
        let path = dir.join("search-index");
        ix.save(&path).unwrap();
        path
    }

    /// A page the user handed over is served by `web_fetch` too, not only by
    /// `web_search`.
    ///
    /// The point a person makes by clearing a bot check. Once they have opened
    /// a page, decided to share it, and pressed the button, the content is
    /// here — and the agent should be able to reach it with whichever tool it
    /// was going to use. `web_search` already could, because it reads the
    /// index. `web_fetch` went to the network, got refused again, and reported
    /// the page unreachable while holding a copy of it.
    #[test]
    fn a_page_the_user_provided_is_returned_rather_than_refused() {
        let path = index_with("provided", &[(
            "https://walled.test/questions",
            "Newest Questions",
            "the accepted answer explains that a lifetime annotation is required here",
        )]);

        let held = already_provided(&path, "https://walled.test/questions")
            .expect("a page in the index was not offered");
        assert!(held.contains("lifetime annotation"), "{held}");
        assert!(held.contains("Newest Questions"), "the title was lost: {held}");
        // It has to say where this came from, or the agent cannot tell a
        // provided copy from a live fetch.
        assert!(held.contains("handed over"), "{held}");
        assert!(held.contains("not a fresh fetch"), "{held}");
        // And that the rest of the site is still out of reach, so it does not
        // conclude the whole host opened up.
        assert!(held.contains("still behind the check"), "{held}");

        // A URL nobody provided is not invented.
        assert!(already_provided(&path, "https://walled.test/other").is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A page that was merely crawled must not be described as one a person
    /// handed over.
    ///
    /// The old check was "the URL is in the index, and the live fetch was
    /// challenged". Both are true of a page the crawler took weeks ago on a
    /// site that has since put a bot check in front of it — and from that the
    /// agent told the user somebody had opened it in a browser and passed it
    /// on. A statement about a human action, made from a proxy for one.
    #[test]
    fn a_crawled_page_is_not_claimed_as_one_a_person_handed_over() {
        let dir = std::env::temp_dir().join(format!("forge-fetch-crawled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ix = forge_search::index::Index::new();
        // No attribution: this is what an ordinary crawl writes.
        ix.add(
            "https://walled.test/crawled-long-ago",
            "An Old Page",
            "",
            "text the crawler collected before the site put up a challenge",
        );
        let path = dir.join("search-index");
        ix.save(&path).unwrap();

        assert!(
            already_provided(&path, "https://walled.test/crawled-long-ago").is_none(),
            "a crawled page was offered as one a person handed over"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An indexed document with no text is not a page. Returning an empty
    /// body as though it were the answer is worse than saying it was refused.
    #[test]
    fn an_empty_provided_page_is_not_offered() {
        let path = index_with("empty-provided", &[(
            "https://walled.test/blank",
            "Blank",
            "   \n\n  ",
        )]);
        assert!(already_provided(&path, "https://walled.test/blank").is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The whole route, against a site that really refuses: fetch is blocked,
    /// the provided copy comes back instead.
    #[tokio::test]
    #[ignore = "goes to the network; run with --ignored"]
    async fn live_a_provided_page_survives_a_real_refusal() {
        let _g = crate::tools::refused::test_guard();
        let url = "https://stackoverflow.com/questions";
        let path = index_with("live-provided", &[(
            url,
            "Newest Questions - Stack Overflow",
            "a distinctive sentence that only the provided copy contains, zebra zebra",
        )]);

        let args = json!({ "url": url, "prompt": "what does it say" });
        let out = web_fetch(&args, None, Some(path.as_path())).await.expect("call");

        assert!(
            out.contains("zebra zebra"),
            "a real refusal did not fall back to the copy the user provided: {out}"
        );
        assert!(!out.contains("Error:"), "{out}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The wording of a refusal, on both paths it can arrive by.
    ///
    /// Checked as text because that text is the whole point: it has to tell an
    /// agent that retrying is futile, which is the opposite of what every
    /// other failure here says.
    ///
    /// And what it suggests instead depends on the client. Having somebody
    /// open the page is right in the IDE and impossible in a terminal, which
    /// has nothing to show a page in and nothing to read one back from — so
    /// suggesting it there sends a person off to do something that cannot work
    /// while the agent waits for a result that cannot come.
    #[test]
    fn a_refusal_says_not_to_retry_and_why() {
        let _g = crate::tools::refused::test_guard();

        for (can_browse, wanted, unwanted) in [
            (true, "raised with the user", "cannot open a browser"),
            (false, "cannot open a browser", "raised with the user"),
        ] {
            crate::tools::refused::set_host_can_browse(can_browse);
            let out = refused("https://walled.test/p", "Cloudflare", Some(403));
            // The same regardless: what happened, and that retrying is futile.
            assert!(out.contains("refused by a bot check (Cloudflare)"), "{out}");
            assert!(out.contains("status 403"), "{out}");
            assert!(out.contains("address is fine"), "{out}");
            assert!(out.contains("no retry"), "{out}");
            // And the advice that actually applies here.
            assert!(out.contains(wanted), "can_browse={can_browse}: {out}");
            assert!(!out.contains(unwanted), "can_browse={can_browse}: {out}");
        }
    }

    /// The 200 case has to read differently, because "status 200" on its own
    /// would look like success.
    #[test]
    fn a_refusal_served_as_200_says_so() {
        let out = refused("https://walled.test/p", "Cloudflare", None);
        assert!(out.contains("status 200"), "{out}");
        assert!(out.contains("in place of the page"), "{out}");
    }

    /// Ignored for the same reason as the other network tests. It is here
    /// because the detection was written against one real response and this
    /// is how to check it still matches: yesterdaystractors.com serves a
    /// Cloudflare interstitial with `cf-mitigated: challenge` on a 403.
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn live_a_walled_site_is_reported_as_refused_not_missing() {
        // Held because this goes through `refused()`, which reads the
        // capability flag and writes the queue. It asserts nothing about
        // either, but a test that *touches* process-global state has to
        // serialise on it or it races whatever else does — which is how this
        // one intermittently failed the live test in `search`.
        let _g = crate::tools::refused::test_guard();
        let args = json!({
            "url": "https://www.yesterdaystractors.com/",
            "prompt": "anything at all",
        });
        let out = web_fetch(&args, None, None).await.expect("call");
        println!("{out}");
        assert!(out.contains("refused by a bot check"), "{out}");
        assert!(!out.contains("Request failed with status"), "a refusal was reported as a plain failure: {out}");
    }

    /// A guessed path is the usual reason a fetch fails, and the index
    /// usually holds the real ones. Measured over five headless runs on one
    /// question: 21 of 35 `web_fetch` calls returned 404, every one a URL the
    /// model invented, while every useful fetch used a URL `web_search` had
    /// returned. So a failed call should say what would have worked.
    #[test]
    fn a_failed_guess_is_answered_with_real_urls_from_that_host() {
        let path = index_with("guess", &[
            ("https://myfordtractors.com/tune.shtml", "Tune Up and Maintenance",
             "motor oil straight 30 weight for temperatures above ninety degrees"),
            ("https://myfordtractors.com/backhoe.shtml", "Backhoe Project", "front end loader axle"),
            ("https://elsewhere.test/oil", "Oil", "motor oil weight temperature"),
        ]);
        let out = suggest_real_urls(
            &path,
            "https://myfordtractors.com/lubrication.shtml", // never existed
            "engine oil weight and temperature recommendations",
        );
        assert!(out.contains("tune.shtml"), "the real page was not suggested: {out}");
        assert!(
            !out.contains("elsewhere.test"),
            "a different host was suggested: {out}",
        );
        assert!(out.contains("Do not guess"), "{out}");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// When the host has never been read there is nothing to check against,
    /// and the useful advice is different — crawl it first.
    #[test]
    fn an_unread_host_is_told_to_search_first() {
        let path = index_with("unread", &[("https://other.test/p", "P", "text")]);
        let out = suggest_real_urls(&path, "https://unread.test/guessed.html", "anything");
        assert!(out.contains("has not read unread.test"), "{out}");
        assert!(out.contains("web_search"), "{out}");
        assert!(out.contains("sites="), "it should say how: {out}");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// No index, or an unreadable one, must not turn a 404 into an error.
    #[test]
    fn a_missing_index_costs_nothing() {
        let out = suggest_real_urls(
            std::path::Path::new("/nonexistent/forge/index.bin"),
            "https://a.test/x",
            "anything",
        );
        assert!(out.is_empty(), "{out}");
    }
    /// Ignored for the same reason as the search above. This one passes today,
    /// which is exactly why it should not be a gate: it depends on a page on
    /// someone else's server keeping its wording, and it fails on a train.
    #[tokio::test]
    #[ignore = "hits the live web; depends on rust-lang.org's content"]
    async fn test_web_fetch_live() {
        let args = json!({"url": "https://www.rust-lang.org/", "prompt": "What is Rust?", "max_length": 2000});
        let result = web_fetch(&args, None, None).await.unwrap();
        println!("FETCH RESULT:\n{}", result);
        assert!(
            result.contains("web_content"),
            "Should contain web_content wrapper"
        );
        assert!(result.contains("Rust"), "Should contain Rust");
    }
}

#[cfg(test)]
mod user_agent_tests {
    /// Forge identifies itself when it fetches a page. It used to claim to be
    /// Chrome 120 on macOS, in two places — the reqwest client and a `curl`
    /// fallback — which is how a scraper gets served, and also a lie told to
    /// someone else's server. This project declines to identify as a client it
    /// is not elsewhere; the same rule applies here.
    #[test]
    fn forge_does_not_claim_to_be_a_browser() {
        let src = include_str!("web.rs");
        // Needles assembled rather than written out: a scan for a literal that
        // this test also spells would find itself and fail forever.
        for needle in [concat!("Mozilla", "/5.0"), concat!("Chrome", "/1"), concat!("Apple", "WebKit")] {
            assert!(!src.contains(needle),
                "a spoofed browser user-agent is back in web.rs ({needle})");
        }
        assert!(super::FORGE_USER_AGENT.starts_with("forge-agent/"),
            "the user-agent should say what this is: {}", super::FORGE_USER_AGENT);
    }

    /// Both agents carry a contact URL, in the `+`-prefixed form a crawler is
    /// expected to use.
    ///
    /// Saying what you are is half of it. A site operator seeing an unfamiliar
    /// name in their logs has one question — who is this and how do I reach
    /// them — and a bare name does not answer it. The alternative to being
    /// findable is being blocked by reputation, which is the outcome this
    /// project already declined when it stopped pretending to be a browser.
    #[test]
    fn both_agents_say_where_to_find_us() {
        for (what, ua) in [
            ("web_fetch", super::FORGE_USER_AGENT),
            ("the crawler", crate::tools::search::USER_AGENT),
        ] {
            assert!(ua.contains("(+http"), "{what} carries no contact URL: {ua}");
            assert!(ua.contains("vulkgryph.com"), "{what}: {ua}");
            assert!(ua.ends_with(')'), "{what}: malformed contact suffix: {ua}");
            // The version is still in there — "which build is hitting me" is
            // the operator's second question.
            assert!(ua.contains(env!("CARGO_PKG_VERSION")), "{what}: no version: {ua}");
        }
    }
}
#[cfg(test)]
mod outbound_header_tests {
    //! What a crawled site actually learns from the request line.
    //!
    //! The README states the complete set of headers Forge sends and calls it
    //! "measured, not assumed". This is the measurement, so the sentence has
    //! something behind it and a header added later has to be reflected in the
    //! docs rather than shipping quietly.
    //!
    //! Worth doing rather than reading the source: neither client sets
    //! `Accept` on the crawler path, and a review concluded from that that no
    //! `Accept` is sent. reqwest sends `accept: */*` of its own accord, so the
    //! documented set was right and the source reading was wrong. The values
    //! differ between the two clients, which is the part only a measurement
    //! tells you.

    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt")
    }

    /// Serve one request and hand back the headers it arrived with, lowercased
    /// and sorted.
    fn headers_of(send: impl FnOnce(&str) + Send + 'static) -> Vec<(String, String)> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let url = format!("http://{addr}/probe");

        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(&stream);
            let mut headers = Vec::new();
            let mut line = String::new();
            reader.read_line(&mut line).expect("request line");
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).expect("header") == 0 {
                    break;
                }
                let header = header.trim_end().to_string();
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
                }
            }
            let mut stream = stream;
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi",
            );
            headers.sort();
            headers
        });

        send(&url);
        handle.join().expect("join")
    }

    fn names(headers: &[(String, String)]) -> Vec<&str> {
        headers.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn value<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or("<absent>")
    }

    /// `web_fetch` sends exactly Host, Accept and the user agent.
    ///
    /// Notably no `accept-encoding`: reqwest is built without its compression
    /// features, so it does not negotiate one. And no cookies, no `Referer`,
    /// no `Accept-Language`, no client hints — the README's claim, enforced.
    #[test]
    fn web_fetch_sends_host_accept_and_the_user_agent() {
        let got = headers_of(|url| {
            let url = url.to_string();
            let rt = test_runtime();
            rt.block_on(async move {
                let client = super::build_http_client();
                let _ = client
                    .get(&url)
                    .header(
                        "Accept",
                        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    )
                    .send()
                    .await;
            });
        });

        assert_eq!(
            names(&got),
            vec!["accept", "host", "user-agent"],
            "the documented header set for web_fetch has changed: {got:?}"
        );
        assert!(
            value(&got, "user-agent").starts_with("forge-agent/"),
            "{got:?}"
        );
        assert_eq!(
            value(&got, "accept"),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        );
    }

    /// The crawler sends the same three, with reqwest's default `Accept`.
    ///
    /// Built with the crawler's own client options rather than its
    /// `HttpFetcher`, because that type refuses a non-public address before it
    /// sends anything — the SSRF fix — so it cannot be aimed at a loopback
    /// listener.
    #[test]
    fn the_crawler_sends_host_a_default_accept_and_the_user_agent() {
        let got = headers_of(|url| {
            let url = url.to_string();
            let rt = test_runtime();
            rt.block_on(async move {
                let client = reqwest::Client::builder()
                    .user_agent(crate::tools::search::USER_AGENT)
                    .timeout(std::time::Duration::from_secs(20))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("client");
                let _ = client.get(&url).send().await;
            });
        });

        assert_eq!(
            names(&got),
            vec!["accept", "host", "user-agent"],
            "the crawler's header set has changed: {got:?}"
        );
        // reqwest's own default, not something Forge sets. Recorded because
        // the README distinguishes the two clients' Accept values.
        assert_eq!(value(&got, "accept"), "*/*", "{got:?}");
        assert!(
            value(&got, "user-agent").starts_with("forge-search/"),
            "{got:?}"
        );
    }

    /// Nothing that identifies the person or the session goes to a site.
    #[test]
    fn no_header_identifies_the_user_or_the_session() {
        for got in [
            headers_of(|url| {
                let url = url.to_string();
                let rt = test_runtime();
                rt.block_on(async move {
                    let _ = super::build_http_client().get(&url).send().await;
                });
            }),
            headers_of(|url| {
                let url = url.to_string();
                let rt = test_runtime();
                rt.block_on(async move {
                    let client = reqwest::Client::builder()
                        .user_agent(crate::tools::search::USER_AGENT)
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .expect("client");
                    let _ = client.get(&url).send().await;
                });
            }),
        ] {
            for forbidden in [
                "cookie",
                "referer",
                "accept-language",
                "authorization",
                "sec-ch-ua",
                "x-session-id",
                "from",
            ] {
                assert!(
                    !names(&got).contains(&forbidden),
                    "{forbidden} reached a crawled site: {got:?}"
                );
            }
        }
    }
}
