//! `thermostat login` and `logout`: gets the user's own Google credentials into the keyring.

use crate::backend::ThermostatBackend;
use crate::backend::oauth::{
    bind_callback_listener, build_authorization_url, build_renewal_url, exchange_auth_code,
    generate_csrf_state, wait_for_oauth_callback,
};
use crate::backend::sdm::{DEFAULT_TOKEN_ENDPOINT, SdmClient, SdmClientConfig};
use crate::config::{AppConfig, KeyringSecretStore, MemorySecretStore, SecretStore, StoredSecrets};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long Google's pages may take.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(600);

const STEPS: &str = "\
Google has each person set up their own access. It takes about 15 minutes and costs
$5, once, paid to Google. Use the personal Google account your Nest is on.

  1. Create a project:  https://console.cloud.google.com/
  2. Turn on the API:   https://console.cloud.google.com/apis/library/smartdevicemanagement.googleapis.com
  3. Consent screen:    https://console.cloud.google.com/auth/audience
     Choose External, then Publish app. Left in Testing, you're signed out every 7 days.
     Publishing needs a home page and a privacy policy link, on a domain of yours, under
     Branding. Without them, add yourself as a test user instead.
  4. OAuth client:      https://console.cloud.google.com/apis/credentials
     Type Web application, with this redirect address:
     {redirect}
  5. Device Access:     https://console.nest.google.com/device-access/
     Pay the $5, then create a project there with the client ID from step 4.

Then enter what you got. Ctrl+C stops, and you can run this again at any time.
";

pub fn login() -> Result<(), String> {
    let mut config = AppConfig::load_default().map_err(|e| e.to_string())?;
    let store = KeyringSecretStore;
    // Also finds out now, not after the sign-in, that the keyring can't be used.
    let saved = store.load_secrets().map_err(|e| e.to_string())?;

    println!("{}", STEPS.replace("{redirect}", &config.redirect_uri()));
    let project_id = ask("Device Access project ID (step 5)", &config.project_id)?;
    check_project_id(&project_id)?;
    let client_id = ask("OAuth client ID (step 4)", &config.client_id)?;
    check_client_id(&client_id)?;
    let reusable = saved
        .client_secret
        .filter(|_| config.client_id.as_ref() == Some(&client_id));
    let client_secret = ask_secret(reusable)?;

    config.project_id = Some(project_id);
    config.client_id = Some(client_id);
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let secrets = runtime.block_on(sign_in(
        &config,
        client_secret,
        false,
        DEFAULT_TOKEN_ENDPOINT,
        open_browser,
    ))?;
    store.save_secrets(&secrets).map_err(|e| e.to_string())?;
    config.save_default().map_err(|e| e.to_string())?;
    println!("\nSigned in.");
    Ok(())
}

/// A new sign-in with everything already saved. Google's page for picking thermostats can fail for
/// an account that has been through it before, so this doesn't go there. The old sign-in stays
/// unless the new one is seen to work.
pub fn renew() -> Result<(), String> {
    let config = AppConfig::load_default().map_err(|e| e.to_string())?;
    let store = KeyringSecretStore;
    let saved = store.load_secrets().map_err(|e| e.to_string())?;
    let (Some(project_id), Some(client_id), Some(client_secret)) =
        (&config.project_id, &config.client_id, saved.client_secret)
    else {
        return Err("There's no sign-in to renew. Run: thermostat login".to_string());
    };
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let secrets = runtime.block_on(async {
        let secrets = sign_in(
            &config,
            client_secret,
            true,
            DEFAULT_TOKEN_ENDPOINT,
            open_browser,
        )
        .await?;
        let client = SdmClient::new(
            SdmClientConfig::new(project_id, client_id),
            secrets.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .map_err(|e| e.to_string())?;
        match client.list_devices().await {
            Ok(found) if !found.is_empty() => Ok(secrets),
            Ok(_) => Err("no thermostats are shared with it".to_string()),
            Err(e) => Err(e.to_string()),
        }
        .map_err(|e| format!("The new sign-in can't be used, so the old one was kept: {e}."))
    })?;
    store.save_secrets(&secrets).map_err(|e| e.to_string())?;
    println!("\nSigned in.");
    Ok(())
}

fn open_browser(url: &str) {
    println!("\nOpening Google in your browser. If it doesn't open, go to:\n{url}\n");
    println!(
        "\"Google hasn't verified this app\" is about your own project: choose Advanced, then continue."
    );
    let _ = open::that_detached(url);
}

pub fn logout() -> Result<String, String> {
    KeyringSecretStore
        .clear_secrets()
        .map_err(|e| e.to_string())?;
    Ok("Removed your Google credentials from this computer. To withdraw access altogether, visit https://myaccount.google.com/connections".to_string())
}

/// Sends the user to Google with `open_url`, waits for them to come back, and trades the code for
/// tokens.
async fn sign_in(
    config: &AppConfig,
    client_secret: String,
    renew: bool,
    token_endpoint: &str,
    open_url: impl FnOnce(&str),
) -> Result<StoredSecrets, String> {
    let project_id = config.project_id.as_deref().unwrap_or_default();
    let client_id = config.client_id.as_deref().unwrap_or_default();
    let redirect_uri = config.redirect_uri();
    let state = generate_csrf_state().map_err(|e| e.to_string())?;
    let url = if renew {
        build_renewal_url(client_id, &redirect_uri, &state)
    } else {
        build_authorization_url(project_id, client_id, &redirect_uri, &state)
    }
    .map_err(|e| e.to_string())?;
    let (listener, _) = bind_callback_listener(config.oauth_port)
        .await
        .map_err(|e| e.to_string())?;
    open_url(&url);
    let callback = wait_for_oauth_callback(listener, state, CancellationToken::new());
    let code = tokio::time::timeout(SIGN_IN_TIMEOUT, callback)
        .await
        .map_err(|_| "Gave up waiting for Google. Run it again when you're ready.".to_string())?
        .map_err(|e| e.to_string())?;
    let tokens = exchange_auth_code(
        token_endpoint,
        client_id,
        &client_secret,
        &code,
        &redirect_uri,
    )
    .await
    .map_err(|e| e.to_string())?;
    // Without one the sign-in would last an hour.
    if tokens.refresh_token.is_none() {
        return Err("Google didn't grant lasting access. Remove this app at https://myaccount.google.com/connections, then try again.".to_string());
    }
    Ok(StoredSecrets {
        client_secret: Some(client_secret),
        access_token: Some(tokens.access_token),
        refresh_token: tokens.refresh_token,
        token_expiry: Some(tokens.expires_at),
    })
}

/// It becomes part of an address, and is easily mistaken for the Google Cloud project's ID.
fn check_project_id(id: &str) -> Result<(), String> {
    let uuid = id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if uuid {
        return Ok(());
    }
    Err("That isn't a Device Access project ID, which looks like 1a2b3c4d-1234-1234-1234-1a2b3c4d5e6f. The Google Cloud project's ID is a different one.".to_string())
}

fn check_client_id(id: &str) -> Result<(), String> {
    if id.ends_with(".apps.googleusercontent.com") {
        return Ok(());
    }
    Err("That isn't an OAuth client ID, which ends in .apps.googleusercontent.com.".to_string())
}

/// Asks for a line, offering what was entered last time.
fn ask(question: &str, current: &Option<String>) -> Result<String, String> {
    match current {
        Some(current) => print!("{question} [{current}]: "),
        None => print!("{question}: "),
    }
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    match (line.trim(), current) {
        ("", Some(current)) => Ok(current.clone()),
        ("", None) => Err("Nothing entered, so nothing was changed.".to_string()),
        (entered, _) => Ok(entered.to_string()),
    }
}

/// Asks for the client secret without showing it.
fn ask_secret(saved: Option<String>) -> Result<String, String> {
    let hint = if saved.is_some() {
        ", or Enter to keep the saved one"
    } else {
        ""
    };
    let entered = rpassword::prompt_password(format!("Client secret (hidden{hint}): "))
        .map_err(|e| e.to_string())?;
    match (entered.trim(), saved) {
        ("", Some(saved)) => Ok(saved),
        ("", None) => Err("Nothing entered, so nothing was changed.".to_string()),
        (entered, _) => Ok(entered.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answers one token request with `reply` and returns what was asked.
    async fn fake_google(reply: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut text = String::new();
            // The form may arrive after the headers.
            while !text.contains("grant_type") {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                text += &String::from_utf8_lossy(&buf[..n]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            );
            stream.write_all((head + reply).as_bytes()).await.unwrap();
            text
        });
        (endpoint, asked)
    }

    async fn run(renew: bool, reply: &'static str) -> (Result<StoredSecrets, String>, String) {
        let port = {
            let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
            free.local_addr().unwrap().port()
        };
        let config = AppConfig {
            project_id: Some("1a2b3c4d-1234-1234-1234-1a2b3c4d5e6f".into()),
            client_id: Some("me.apps.googleusercontent.com".into()),
            oauth_port: port,
            ..AppConfig::default()
        };
        let (endpoint, asked) = fake_google(reply).await;
        let result = sign_in(&config, "hush".into(), renew, &endpoint, |url| {
            assert_eq!(url.contains("partnerconnections"), !renew);
            // The browser: Google sends the user back with the state it was given.
            let url = url::Url::parse(url).unwrap();
            let state = url.query_pairs().find(|(k, _)| k == "state").unwrap().1;
            let back = format!("http://127.0.0.1:{port}/callback?code=the-code&state={state}");
            tokio::spawn(async move { reqwest::get(back).await.unwrap() });
        })
        .await;
        (result, asked.await.unwrap())
    }

    #[tokio::test]
    async fn signing_in_trades_the_code_for_lasting_tokens() {
        for renew in [false, true] {
            signs_in(renew).await;
        }
    }

    async fn signs_in(renew: bool) {
        let (result, asked) = run(
            renew,
            r#"{"access_token":"a","refresh_token":"r","expires_in":3600}"#,
        )
        .await;
        let secrets = result.unwrap();
        assert!(secrets.is_authenticated());
        assert_eq!(secrets.refresh_token.as_deref(), Some("r"));
        assert_eq!(secrets.client_secret.as_deref(), Some("hush"));
        assert!(asked.contains("code=the-code"));
        assert!(asked.contains("client_secret=hush"));
    }

    #[tokio::test]
    async fn a_sign_in_that_would_not_last_is_refused() {
        let (result, _) = run(false, r#"{"access_token":"a","expires_in":3600}"#).await;
        assert!(result.unwrap_err().contains("lasting access"));
    }

    #[test]
    fn mixed_up_ids_are_caught() {
        assert!(check_project_id("1a2b3c4d-1234-1234-1234-1a2b3c4d5e6f").is_ok());
        for wrong in [
            "my-home-471203",
            "",
            "../../elsewhere",
            "me.apps.googleusercontent.com",
        ] {
            assert!(check_project_id(wrong).is_err(), "{wrong}");
        }
        assert!(check_client_id("123-abc.apps.googleusercontent.com").is_ok());
        assert!(check_client_id("GOCSPX-something").is_err());
    }
}
