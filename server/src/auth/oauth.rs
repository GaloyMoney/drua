use std::future::Future;
use std::pin::Pin;

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Redirect},
};
use axum_extra::extract::cookie::{Cookie, CookieJar};
use oauth2::{
    AsyncHttpClient, AuthorizationCode, CsrfToken, HttpClientError, HttpRequest, HttpResponse,
    Scope, TokenResponse,
};
use serde::Deserialize;
use tower_sessions::Session;
use tracing::instrument;

struct ReqwestHttpClient(reqwest::Client);

impl<'c> AsyncHttpClient<'c> for ReqwestHttpClient {
    type Error = HttpClientError<reqwest::Error>;
    type Future =
        Pin<Box<dyn Future<Output = Result<HttpResponse, Self::Error>> + Send + Sync + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(async move {
            let response = self
                .0
                .execute(request.try_into().map_err(Box::new)?)
                .await
                .map_err(Box::new)?;

            let mut builder = oauth2::http::Response::builder()
                .status(response.status())
                .version(response.version());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            builder
                .body(response.bytes().await.map_err(Box::new)?.to_vec())
                .map_err(HttpClientError::Http)
        })
    }
}

use super::error::AuthError;
use crate::AppState;

const CSRF_COOKIE_NAME: &str = "oauth_csrf_token";

#[derive(Debug, Deserialize)]
pub struct CallbackParams {
    code: String,
    state: String,
}

#[derive(Debug, Deserialize)]
struct GitHubUser {
    id: u64,
    login: String,
    email: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubTeam {
    slug: String,
    organization: GitHubOrganization,
}

#[derive(Debug, Deserialize)]
struct GitHubOrganization {
    login: String,
}

#[instrument(name = "web.auth.github_redirect", skip_all)]
pub async fn github_redirect(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<impl IntoResponse, AuthError> {
    let (auth_url, csrf_token) = state
        .oauth_client
        .authorize_url(CsrfToken::new_random)
        .add_scope(Scope::new("read:user".to_string()))
        .add_scope(Scope::new("user:email".to_string()))
        .add_scope(Scope::new("read:org".to_string()))
        .url();

    let cookie = Cookie::build((CSRF_COOKIE_NAME, csrf_token.secret().clone()))
        .path("/")
        .http_only(true)
        .same_site(axum_extra::extract::cookie::SameSite::Lax)
        .build();

    Ok((jar.add(cookie), Redirect::temporary(auth_url.as_str())))
}

#[instrument(name = "web.auth.github_callback", skip_all)]
pub async fn github_callback(
    State(state): State<AppState>,
    jar: CookieJar,
    session: Session,
    Query(params): Query<CallbackParams>,
) -> Result<impl IntoResponse, AuthError> {
    let stored_csrf = jar.get(CSRF_COOKIE_NAME).map(|c| c.value().to_string());

    match stored_csrf {
        Some(ref csrf) if csrf == &params.state => {}
        _ => return Err(AuthError::CsrfMismatch),
    }

    let http_client = ReqwestHttpClient(reqwest::Client::new());
    let token_result = state
        .oauth_client
        .exchange_code(AuthorizationCode::new(params.code))
        .request_async(&http_client)
        .await
        .map_err(|e| AuthError::OAuth(e.to_string()))?;

    let access_token = token_result.access_token().secret();
    let github_user = fetch_github_user(access_token).await?;

    if state.github_allowed_teams.is_empty() {
        tracing::error!(
            github_id = github_user.id,
            "rejecting GitHub login because no team allowlist is configured"
        );
        return Err(AuthError::TeamNotAuthorized);
    }
    let user_teams = fetch_github_teams(access_token).await?;
    if !github_team_is_allowed(&state.github_allowed_teams, &user_teams) {
        tracing::warn!(
            github_id = github_user.id,
            "user not in any allowed GitHub team"
        );
        return Err(AuthError::TeamNotAuthorized);
    }

    let github_id_str = github_user.id.to_string();
    let user = match state.app.users().find_by_github_id(&github_id_str).await? {
        Some(user) => user,
        None => {
            state
                .app
                .users()
                .create_from_github_login(
                    github_id_str,
                    github_user.email,
                    github_user.name,
                    Some(github_user.login),
                )
                .await?
        }
    };

    session.insert("user_id", user.id).await?;

    let remove_cookie = Cookie::build((CSRF_COOKIE_NAME, ""))
        .path("/")
        .removal()
        .build();

    let redirect_to = session
        .remove::<String>("cli_return_to")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "/".to_string());
    Ok((jar.add(remove_cookie), Redirect::temporary(&redirect_to)))
}

fn github_team_is_allowed(allowed_teams: &[String], user_teams: &[GitHubTeam]) -> bool {
    !allowed_teams.is_empty()
        && user_teams.iter().any(|team| {
            let full_slug = format!("{}/{}", team.organization.login, team.slug);
            allowed_teams
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&full_slug))
        })
}

async fn fetch_github_user(access_token: &str) -> Result<GitHubUser, reqwest::Error> {
    reqwest::Client::new()
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("User-Agent", "drua")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json::<GitHubUser>()
        .await
}

async fn fetch_github_teams(access_token: &str) -> Result<Vec<GitHubTeam>, reqwest::Error> {
    reqwest::Client::new()
        .get("https://api.github.com/user/teams")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("User-Agent", "drua")
        .header("Accept", "application/vnd.github+json")
        .query(&[("per_page", "100")])
        .send()
        .await?
        .error_for_status()?
        .json::<Vec<GitHubTeam>>()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team(org: &str, slug: &str) -> GitHubTeam {
        GitHubTeam {
            slug: slug.to_string(),
            organization: GitHubOrganization {
                login: org.to_string(),
            },
        }
    }

    #[test]
    fn empty_team_allowlist_is_never_authorized() {
        assert!(!github_team_is_allowed(&[], &[team("GaloyMoney", "dev")]));
    }

    #[test]
    fn only_configured_team_is_authorized() {
        let allowed = vec!["GaloyMoney/dev".to_string()];
        assert!(github_team_is_allowed(
            &allowed,
            &[team("galoymoney", "DEV")]
        ));
        assert!(!github_team_is_allowed(
            &allowed,
            &[team("GaloyMoney", "other")]
        ));
    }
}
