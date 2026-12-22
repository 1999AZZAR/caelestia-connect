use std::time::Duration;

pub const MAX_UNPAIRED: usize = 16;
pub const MAX_UNPAIRED_PER_ADDRESS: usize = 4;
pub const RECONNECT_GRACE: Duration = Duration::from_secs(5);
pub const IDLE_UNPAIRED: Duration = Duration::from_secs(60);

/// Whether a new authenticated link takes over from the one already listed for a device.
pub struct Replacement {
    pub paired: bool,
    pub address_changed: bool,
    pub dialed: bool,
    pub preferred: bool,
    pub old_preferred: bool,
    pub old_age: Duration,
}

impl Replacement {
    pub fn allowed(&self) -> bool {
        // An inbound connection long after the first one means the peer gave up on it.
        let reconnected = self.paired && !self.dialed && self.old_age >= RECONNECT_GRACE;
        self.address_changed || reconnected || self.preferred && !self.old_preferred
    }
}

/// An unpaired link without a pending pair request.
pub struct Idle<'a> {
    pub id: &'a str,
    pub age: Duration,
}

/// The oldest link that may make room once every unpaired slot is taken.
pub fn evictable<'a>(idle: impl Iterator<Item = Idle<'a>>) -> Option<&'a str> {
    idle.filter(|link| link.age >= IDLE_UNPAIRED)
        .max_by_key(|link| link.age)
        .map(|link| link.id)
}

pub fn address_has_room(loopback: bool, unpaired_from_address: usize) -> bool {
    loopback || unpaired_from_address < MAX_UNPAIRED_PER_ADDRESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbound_again(old_age: u64) -> Replacement {
        Replacement {
            paired: true,
            address_changed: false,
            dialed: false,
            preferred: false,
            old_preferred: true,
            old_age: Duration::from_secs(old_age),
        }
    }

    #[test]
    fn a_later_inbound_link_replaces_the_old_one() {
        assert!(inbound_again(5).allowed());
        assert!(!inbound_again(1).allowed());
        assert!(
            !Replacement {
                paired: false,
                ..inbound_again(60)
            }
            .allowed()
        );
        assert!(
            !Replacement {
                dialed: true,
                ..inbound_again(60)
            }
            .allowed()
        );
    }

    #[test]
    fn only_the_oldest_idle_link_is_evicted() {
        let link = |id, age| Idle {
            id,
            age: Duration::from_secs(age),
        };
        assert_eq!(
            evictable([link("new", 10), link("old", 90), link("older", 120)].into_iter()),
            Some("older")
        );
        assert_eq!(evictable([link("new", 59)].into_iter()), None);
    }

    #[test]
    fn one_address_cannot_take_every_unpaired_slot() {
        assert!(address_has_room(false, 3));
        assert!(!address_has_room(false, 4));
        assert!(address_has_room(true, 40));
    }
}
