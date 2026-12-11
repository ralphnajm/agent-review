//! The people tasks are for and watched by ([`Party::Person`]): each an
//! entity with an id, a name, an avatar and an optional email, and its accounts on
//! hosts, so that people brought in from one (such as Linear) can be
//! assigned and watch. The operator is the first, built in: the app shows
//! them as their profile in the open project has them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use ar_data::{Entity, Error, Reader};

use crate::model::{OPERATOR, Party};
use crate::remote::{Account, Host};

/// A person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Where their picture is: a URL, or a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Their account on each host they're on.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<Host, Account>,
}

impl Entity for Person {
    const KIND: &'static str = "person";
    fn id(&self) -> String {
        self.id.clone()
    }
}

impl Person {
    /// The person using the app, until their profile fills them in.
    pub fn operator() -> Self {
        Self { id: OPERATOR.to_owned(), name: "You".into(), email: None, avatar: None, accounts: BTreeMap::new() }
    }

    pub fn party(&self) -> Party {
        Party::Person { id: self.id.clone() }
    }

    pub fn is_operator(&self) -> bool {
        self.id == OPERATOR
    }
}

/// Everyone tasks can be for: the operator first, then the others by name.
pub fn all(read: &Reader<'_>) -> Result<Vec<Person>, Error> {
    let mut stored = read.all::<Person>()?;
    let operator = stored.iter().position(Person::is_operator).map_or_else(Person::operator, |at| stored.remove(at));
    stored.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    Ok(std::iter::once(operator).chain(stored).collect())
}

#[cfg(test)]
mod tests {
    use ar_data::{Action, Refused, Tx};

    use super::*;

    #[derive(Debug)]
    struct Put(Vec<Person>);

    impl Action for Put {
        fn name(&self) -> &'static str {
            "test.people"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for person in &self.0 {
                tx.put(person);
            }
            Ok(())
        }
    }

    #[test]
    fn the_operator_comes_first_then_the_others_by_name() {
        let hub = ar_data::Hub::in_memory().unwrap();
        assert_eq!(hub.read(all).unwrap(), [Person::operator()]);
        let person = |id: &str, name: &str| Person {
            id: id.into(),
            name: name.into(),
            email: Some(format!("{id}@example.com")),
            avatar: None,
            accounts: BTreeMap::from([(Host::Linear, Account { id: format!("lin-{id}"), login: None, url: None })]),
        };
        hub.apply(&ar_data::Actor::App, &Put(vec![person("zed", "Zed"), person("ada", "ada")])).unwrap();
        let ids: Vec<String> = hub.read(all).unwrap().into_iter().map(|person| person.id).collect();
        assert_eq!(ids, [OPERATOR, "ada", "zed"]);
        assert_eq!(hub.read(all).unwrap()[1].party(), Party::Person { id: "ada".into() });
    }
}
