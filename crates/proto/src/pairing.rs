//! What lets a new device in: an invite pairs a client with a server, and a link asks an account's member to let a
//! device in. Each carries a one-time secret, and the server to dial with the id to check it against.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::hmac;

use crate::account::{AccountId, Digest};
use crate::device::{DeviceId, PublicKeys};
use crate::remote::{self, EndpointId, RelayUrl};
use crate::schema::{Shape, arg_shape, spelled};

const SECRET_BYTES: usize = 16;
const SCHEME: &str = "octopus";
const LINK_LABEL: &[u8] = b"octopus link";
const PROOF_LABEL: &[u8] = b"octopus link proof";
const NUMBER_LABEL: &[u8] = b"octopus link number";
const COMMIT_LABEL: &[u8] = b"octopus link commitment";

pub type LinkId = Digest;

/// The one-time secret of an invite or a link.
#[derive(Clone, Copy)]
pub struct Secret([u8; SECRET_BYTES]);

impl Secret {
    pub fn random() -> Self {
        let mut bytes = [0; SECRET_BYTES];
        aws_lc_rs::rand::fill(&mut bytes).expect("the system RNG works");
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        verify_slices_are_equal(&self.0, &other.0).is_ok()
    }
}

impl Eq for Secret {}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

impl FromStr for Secret {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(text).ok().and_then(|bytes| bytes.try_into().ok());
        bytes.map(Self).ok_or_else(|| format!("a one-time secret is {} hex digits", 2 * SECRET_BYTES))
    }
}

/// A server on another machine: the id its proof is checked against, and the endpoint and relay it is dialled at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reach {
    pub server: DeviceId,
    pub endpoint: EndpointId,
    pub relay: RelayUrl,
}

impl Reach {
    pub fn of(server: &PublicKeys, relay: RelayUrl) -> Self {
        Self { server: server.id(), endpoint: server.endpoint(), relay }
    }

    /// `octopus://<server id>?<name>=<value>…&at=<endpoint>&relay=<relay URL>`.
    fn url(&self, named: &[(&str, String)]) -> String {
        let mut url = url::Url::parse(&format!("{SCHEME}://{}", self.server.hex())).expect("a hex host is a URL");
        url.query_pairs_mut()
            .extend_pairs(named)
            .append_pair("at", &self.endpoint.to_string())
            .append_pair("relay", self.relay.as_str());
        url.into()
    }

    /// Reads what `url` writes, as `what`, beside the value of each of `names`.
    fn parse<const N: usize>(text: &str, what: &str, names: [&str; N]) -> Result<(Self, [String; N]), String> {
        let named: String = names.iter().map(|name| format!("{name}=<{name}>&")).collect();
        let shape = format!("{what} is {SCHEME}://<server id>?{named}at=<endpoint>&relay=<relay URL>");
        let url = url::Url::parse(text.trim()).map_err(|error| format!("{shape}: {error}"))?;
        let bare = url.username().is_empty() && url.password().is_none() && url.port().is_none();
        let server = match (url.scheme(), url.host_str(), url.path(), url.fragment()) {
            (SCHEME, Some(server), "", None) if bare => DeviceId::from_hex(server)?,
            _ => return Err(shape),
        };
        let mut values = BTreeMap::new();
        for (name, value) in url.query_pairs() {
            if !names.contains(&name.as_ref()) && !["at", "relay"].contains(&name.as_ref()) {
                return Err(format!("{what} has no {name}; {shape}"));
            }
            if values.insert(name.to_string(), value.into_owned()).is_some() {
                return Err(format!("{what} names one {name}"));
            }
        }
        let missing: Vec<&str> =
            names.into_iter().chain(["at", "relay"]).filter(|name| !values.contains_key(*name)).collect();
        if !missing.is_empty() {
            return Err(format!("{what} names no {}", missing.join(" and no ")));
        }
        let mut take = |name: &str| values.remove(name).expect("every name has its value");
        let at = take("at");
        let endpoint = at.parse().map_err(|error| format!("endpoint {at:?}: {error}"))?;
        let relay = remote::relay(&take("relay"))?;
        Ok((Self { server, endpoint, relay }, names.map(take)))
    }
}

/// Pairs one client with the server that offers it.
#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    pub code: Secret,
    pub reach: Reach,
}

impl fmt::Display for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reach.url(&[("code", self.code.to_string())]))
    }
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Invite({:?})", self.reach)
    }
}

impl FromStr for Invite {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (reach, [code]) = Reach::parse(text, "an invite", ["code"])?;
        Ok(Self { code: code.parse()?, reach })
    }
}

/// Asks the member that made it to let one device into `account`, through the server it names. That server never
/// learns the secret, so it can neither ask in the device's place nor answer in the member's.
#[derive(Clone, PartialEq, Eq)]
pub struct Link {
    pub secret: Secret,
    pub account: AccountId,
    pub reach: Reach,
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reach.url(&[("link", self.secret.to_string()), ("account", self.account.to_string())]))
    }
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Link({:?}, {:?})", self.account, self.reach)
    }
}

impl FromStr for Link {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (reach, [secret, account]) = Reach::parse(text, "a link", ["link", "account"])?;
        Ok(Self { secret: secret.parse()?, account: account.parse()?, reach })
    }
}

spelled!(Secret, Invite, Link);
arg_shape!(Shape::Text => Secret, Invite, Link);

/// What a server knows the link of `secret` by, which tells it nothing of the secret.
pub fn link_id(secret: &Secret) -> LinkId {
    Digest::of(&[LINK_LABEL, secret.as_bytes()])
}

/// Shows that `device`, under `name`, read the link of `secret`. A server that holds the link cannot make one.
pub fn link_proof(secret: &Secret, device: &DeviceId, name: &str) -> Digest {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, &[PROOF_LABEL, device.as_bytes(), name.as_bytes()].concat());
    Digest(tag.as_ref().try_into().expect("an HMAC-SHA-256 is 32 bytes"))
}

/// A random number one side of a link draws for the six digits both show.
pub fn draw() -> Digest {
    let mut bytes = [0; 32];
    aws_lc_rs::rand::fill(&mut bytes).expect("the system RNG works");
    Digest(bytes)
}

/// What binds the joining device to the number it drew before it learns the other's.
pub fn commitment(drawn: &Digest) -> Digest {
    Digest::of(&[COMMIT_LABEL, drawn.as_bytes()])
}

/// The six digits both devices show, which neither chose: the joining device committed to its number before the
/// offering device revealed its own.
pub fn link_number(offered: &Digest, joined: &Digest) -> String {
    let Digest(hash) = Digest::of(&[NUMBER_LABEL, offered.as_bytes(), joined.as_bytes()]);
    let number = u32::from_be_bytes(*hash.first_chunk().expect("a SHA-256 holds four bytes")) % 1_000_000;
    format!("{:03} {:03}", number / 1000, number % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::Account;
    use crate::device::DeviceKey;

    #[test]
    fn an_invite_and_a_link_round_trip_and_name_what_is_wrong_with_a_bad_one() {
        let relay: RelayUrl = "https://euc1-1.relay.n0.iroh.link./".parse().expect("a relay URL");
        let reach = Reach::of(DeviceKey::generate().public(), relay);
        let invite = Invite { code: Secret::random(), reach: reach.clone() };
        assert_eq!(invite.to_string().parse::<Invite>(), Ok(invite.clone()));
        let account = Account::first(DeviceKey::generate().public()).id();
        let link = Link { secret: Secret::random(), account, reach: reach.clone() };
        assert_eq!(link.to_string().parse::<Link>(), Ok(link.clone()));
        assert!(link.to_string().parse::<Invite>().is_err() && invite.to_string().parse::<Link>().is_err());
        let (code, id, at) = (invite.code.to_string(), reach.server.hex(), reach.endpoint.to_string());
        let relay = "relay=https%3A%2F%2Frelay.example.%2F";
        let bad = [
            (format!("https://{id}?code={code}&at={at}&{relay}"), "an invite is octopus://"),
            (format!("octopus://{id}?code={code}&at=00&{relay}"), "endpoint \"00\""),
            (format!("octopus://{id}?code={code}&at={at}&relay=ftp%3A%2F%2Fx%2F"), "not http or https"),
            (format!("octopus://{id}"), "names no code and no at and no relay"),
            (format!("octopus://{id}?code={code}&code={code}&at={at}&{relay}"), "names one code"),
            (format!("octopus://{id}:7300?code={code}&at={at}&{relay}"), "an invite is octopus://"),
            (format!("octopus://{id}?code={code}&at={at}&{relay}&port=1"), "has no port"),
        ];
        for (text, error) in bad {
            let refused = text.parse::<Invite>().expect_err(&text);
            assert!(refused.contains(error), "{text}: {refused}");
        }
    }

    #[test]
    fn a_link_proves_one_device_under_one_name_and_both_sides_draw_the_digits() {
        let (phone, thief, secret) = (DeviceKey::generate(), DeviceKey::generate(), Secret::random());
        let (offered, joined) = (draw(), draw());
        let number = link_number(&offered, &joined);
        let groups: Vec<&str> = number.split(' ').collect();
        assert!(groups.len() == 2 && groups.iter().all(|group| group.len() == 3 && group.parse::<u16>().is_ok()));
        assert_eq!(number, link_number(&offered, &joined));
        assert_ne!(number, link_number(&offered, &draw()));
        assert_eq!(commitment(&joined), commitment(&joined));
        assert_ne!(commitment(&joined), commitment(&offered));
        let proof = link_proof(&secret, &phone.id(), "phone");
        assert_eq!(proof, link_proof(&secret, &phone.id(), "phone"));
        for other in [
            link_proof(&secret, &thief.id(), "phone"),
            link_proof(&secret, &phone.id(), "thief"),
            link_proof(&Secret::random(), &phone.id(), "phone"),
        ] {
            assert_ne!(proof, other);
        }
    }
}
