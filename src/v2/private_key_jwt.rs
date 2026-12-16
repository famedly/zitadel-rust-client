// SPDX-FileCopyrightText: 2025 Famedly GmbH (info@famedly.com)
//
// SPDX-License-Identifier: Apache-2.0

//! Private key jwt for the service account or app
//! This is used to authenticate the service account or app to the Zitadel API

use std::path::PathBuf;

use anyhow_ext::Result;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

/// How long a newly signed assertion is valid
const LIFETIME: Duration = Duration::minutes(59);
/// How long before its `exp` an assertion is renewed, so it never expires in
/// flight or by clock skew between us and Zitadel
const RENEW_MARGIN: Duration = Duration::minutes(5);

/// Service account for the private key jwt
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct PrivateKeyJWTFile {
	pub(crate) r#type: KeyType,
	#[serde(rename = "keyId")]
	pub(crate) key_id: String,
	pub(crate) key: String,
	/// Service account user id or app client id, depending on [`KeyType`].
	#[serde(alias = "userId", alias = "clientId")]
	pub(crate) id: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub(crate) enum KeyType {
	#[serde(rename = "serviceaccount")]
	ServiceAccount,
	#[serde(rename = "application")]
	App,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Claims {
	iss: String,
	sub: String,
	aud: String,
	iat: i64,
	exp: i64,
}

/// Jwt made from the service account private key
#[derive(Clone)]
pub(crate) struct PrivateKeyJWT {
	/// Type of the private key jwt
	pub key_type: KeyType,
	/// Token for authenticating the requests
	pub token: String,
	/// Time from which the token is renewed: [`RENEW_MARGIN`] before its `exp`
	renew_at: OffsetDateTime,

	header: Header,
	claims: Claims,
	key: EncodingKey,
}

impl PrivateKeyJWT {
	/// Create a new private key jwt
	pub async fn new(aud: String, private_key_jwt_file: &PathBuf) -> Result<Self> {
		let private_key_jwt_file: PrivateKeyJWTFile =
			serde_json::from_str(tokio::fs::read_to_string(private_key_jwt_file).await?.as_ref())?;

		let mut header = Header::new(Algorithm::RS256);
		header.kid = Some(private_key_jwt_file.key_id.clone());

		let claims = Claims {
			iss: private_key_jwt_file.id.clone(),
			sub: private_key_jwt_file.id,
			aud,
			// Set by `renew`
			iat: 0,
			exp: 0,
		};
		let key = EncodingKey::from_rsa_pem(private_key_jwt_file.key.as_bytes())?;

		Self::from_parts(private_key_jwt_file.r#type, header, claims, key)
	}

	fn from_parts(
		key_type: KeyType,
		header: Header,
		claims: Claims,
		key: EncodingKey,
	) -> Result<Self> {
		let mut jwt = Self {
			key_type,
			token: String::new(),
			renew_at: OffsetDateTime::UNIX_EPOCH,
			header,
			claims,
			key,
		};
		jwt.renew()?;
		Ok(jwt)
	}

	/// Get the token
	/// If the token is expired or about to, a new token will be generated
	pub fn get_token(&mut self) -> Result<String> {
		if self.is_expired() {
			self.renew()?;
		}
		Ok(self.token.clone())
	}

	/// Check if the token is expired or expires within [`RENEW_MARGIN`]
	#[must_use]
	pub fn is_expired(&self) -> bool {
		OffsetDateTime::now_utc() >= self.renew_at
	}

	pub fn renew(&mut self) -> Result<()> {
		let now = OffsetDateTime::now_utc();
		self.claims.iat = now.unix_timestamp();
		self.claims.exp = (now + LIFETIME).unix_timestamp();
		// From the whole-second `exp` Zitadel sees, not the more precise time
		self.renew_at = OffsetDateTime::from_unix_timestamp(self.claims.exp)? - RENEW_MARGIN;

		self.token = jsonwebtoken::encode(&self.header, &self.claims, &self.key)?;
		Ok(())
	}
}

impl std::fmt::Debug for PrivateKeyJWT {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{{renew_at: {:?}, aud: {}}}", self.renew_at, self.claims.aud)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn private_key_jwt() -> Result<PrivateKeyJWT> {
		let pem = include_str!("../../tests/fixtures/test-rsa.key");
		let claims = Claims {
			iss: "id".to_owned(),
			sub: "id".to_owned(),
			aud: "aud".to_owned(),
			iat: 0,
			exp: 0,
		};
		PrivateKeyJWT::from_parts(
			KeyType::ServiceAccount,
			Header::new(Algorithm::RS256),
			claims,
			EncodingKey::from_rsa_pem(pem.as_bytes())?,
		)
	}

	#[test]
	fn renews_before_exp() -> Result<()> {
		let mut jwt = private_key_jwt()?;
		assert!(!jwt.is_expired());
		assert_eq!(
			jwt.renew_at,
			OffsetDateTime::from_unix_timestamp(jwt.claims.exp)? - RENEW_MARGIN
		);

		// About to expire: within the margin, though `exp` is still ahead
		let soon = OffsetDateTime::now_utc() + Duration::minutes(4);
		jwt.claims.exp = soon.unix_timestamp();
		jwt.renew_at = soon - RENEW_MARGIN;
		assert!(jwt.is_expired());

		jwt.get_token()?;
		assert!(!jwt.is_expired());
		assert!(
			jwt.claims.exp > (OffsetDateTime::now_utc() + Duration::minutes(58)).unix_timestamp()
		);
		Ok(())
	}

	#[test]
	fn debug_does_not_print_the_token() -> Result<()> {
		let jwt = private_key_jwt()?;
		assert!(!format!("{jwt:?}").contains(&jwt.token));
		Ok(())
	}
}
