use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use octobot_lib::github;

// Every team ever requested to review each PR. A review webhook does not name the
// team request it satisfied. Teams are never removed, even on a
// `review_request_removed` webhook, since GitHub may report a satisfied request
// that way too.
pub struct RequestedTeamsCache {
    entries: Mutex<HashMap<(String, u32), Entry>>,
    ttl: Duration,
}

struct Entry {
    teams: Vec<github::Team>,
    updated: Instant,
}

impl RequestedTeamsCache {
    pub fn new(ttl: Duration) -> RequestedTeamsCache {
        RequestedTeamsCache {
            entries: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    pub fn get(&self, repo: &github::Repo, number: u32) -> Vec<github::Team> {
        let entries = self.entries.lock().unwrap();
        match entries.get(&key(repo, number)) {
            Some(entry) if Instant::now() < entry.updated + self.ttl => entry.teams.clone(),
            _ => vec![],
        }
    }

    pub fn add(&self, repo: &github::Repo, number: u32, teams: &[github::Team]) {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        let key = key(repo, number);
        if teams.is_empty() && !entries.contains_key(&key) {
            return;
        }
        let entry = entries.entry(key).or_insert_with(|| Entry {
            teams: vec![],
            updated: now,
        });
        if now >= entry.updated + self.ttl {
            entry.teams.clear();
        }
        for team in teams {
            if !entry.teams.iter().any(|t| t.id == team.id) {
                entry.teams.push(team.clone());
            }
        }
        entry.updated = now;
    }

    pub fn clean(&self) {
        let now = Instant::now();
        self.entries
            .lock()
            .unwrap()
            .retain(|_, entry| now < entry.updated + self.ttl);
    }

    pub fn entry_count(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
}

fn key(repo: &github::Repo, number: u32) -> (String, u32) {
    (repo.full_name.clone(), number)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(3600);

    fn repo() -> github::Repo {
        github::Repo::parse("http://the-github-host/some-user/some-repo").unwrap()
    }

    fn team(id: u32) -> github::Team {
        github::Team::new(id, &format!("team{}", id))
    }

    fn ids(cache: &RequestedTeamsCache) -> Vec<u32> {
        cache.get(&repo(), 32).iter().map(|t| t.id).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn test_keeps_every_team_requested() {
        let cache = RequestedTeamsCache::new(TTL);
        cache.add(&repo(), 32, &[]);
        assert_eq!(0, cache.entry_count());
        cache.add(&repo(), 32, &[team(1), team(2)]);
        cache.add(&repo(), 32, &[team(2)]);
        cache.add(&repo(), 32, &[]);
        cache.add(&repo(), 32, &[team(3)]);
        assert_eq!(vec![1, 2, 3], ids(&cache));
        assert!(cache.get(&repo(), 33).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_expires_from_last_webhook() {
        let cache = RequestedTeamsCache::new(TTL);
        cache.add(&repo(), 32, &[team(1)]);
        tokio::time::advance(TTL / 2).await;
        cache.add(&repo(), 32, &[]);
        tokio::time::advance(TTL / 2).await;
        assert_eq!(vec![1], ids(&cache));

        tokio::time::advance(TTL).await;
        assert!(cache.get(&repo(), 32).is_empty());
        cache.add(&repo(), 32, &[team(2)]);
        assert_eq!(vec![2], ids(&cache));

        tokio::time::advance(TTL).await;
        cache.clean();
        assert_eq!(0, cache.entry_count());
    }
}
