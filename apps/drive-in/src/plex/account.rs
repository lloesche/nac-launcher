//! The thread that talks to the account: links the unit, lists the servers, and finds the way to
//! the chosen one, again whenever it is lost.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nac_app::runtime::log;

use super::api::{Api, Trouble};
use super::desk::{AccountTask, Change, Desk, SearchTask};
use super::entries::{name, number, text};
use super::route::{Address, Resource, Route, race};
use super::{Event, Failure, Request};

/// How long a code lasts if the account doesn't say, and the longest we believe.
const CODE_TIME: Duration = Duration::from_secs(15 * 60);

pub struct Account {
    api: Arc<Api>,
    desk: Arc<Desk>,
    code_pause: Duration,
    token: Option<String>,
    /// The code that is shown.
    code: Option<Code>,
    /// As the account listed them last.
    servers: Vec<Resource>,
}

struct Code {
    pin: String,
    ask_at: Instant,
    expires: Instant,
}

/// Why a search ended without a way.
enum Miss {
    /// Something else comes first.
    Yielded,
    Unlinked,
    Failed(Failure),
}

impl Account {
    /// `code_pause` lies between two questions whether the code was entered.
    pub fn new(
        api: Arc<Api>,
        desk: Arc<Desk>,
        code_pause: Duration,
        token: Option<String>,
    ) -> Self {
        Self { api, desk, code_pause, token, code: None, servers: Vec::new() }
    }

    pub fn run(mut self) {
        while let Some(task) = self.desk.account_task(self.code.as_ref().map(|code| code.ask_at)) {
            match task {
                AccountTask::Answer(request) => self.answer(request),
                AccountTask::AskForLink => self.ask_for_link(),
                AccountTask::Search(task) => self.search(task),
            }
        }
    }

    fn answer(&mut self, request: Request) {
        match request {
            Request::NewCode => {
                if let Err(trouble) = self.new_code() {
                    self.fail(request, trouble.into());
                }
            }
            Request::Servers => match self.load_servers() {
                Ok(()) => {
                    let servers = self.servers.iter().map(Resource::server).collect();
                    self.desk.tell(Event::Servers(servers));
                }
                Err(Trouble::Denied) => self.unlink(),
                Err(trouble) => self.fail(request, trouble.into()),
            },
            other => unreachable!("the desk hands {other:?} to other threads"),
        }
    }

    fn fail(&self, request: Request, why: Failure) {
        self.desk.tell(Event::Failed { request, why });
    }

    fn new_code(&mut self) -> Result<(), Trouble> {
        self.code = None;
        let answer = self.api.new_pin()?;
        let pin = name(&answer, "id").ok_or(Trouble::Garbled)?;
        let code = text(&answer, "code").ok_or(Trouble::Garbled)?.to_owned();
        let lasts = number(&answer, "expiresIn").map_or(CODE_TIME, Duration::from_secs);
        let now = Instant::now();
        self.code =
            Some(Code { pin, ask_at: now + self.code_pause, expires: now + lasts.min(CODE_TIME) });
        self.desk.tell(Event::Code { code });
        Ok(())
    }

    /// Asks whether the code was entered. A failed call changes nothing: the next one follows.
    fn ask_for_link(&mut self) {
        let Some(code) = &mut self.code else { return };
        let answer = self.api.pin(&code.pin);
        let now = Instant::now();
        code.ask_at = now + self.code_pause;

        let token = answer.as_ref().ok().and_then(|answer| text(answer, "authToken"));
        if let Some(token) = token {
            let token = token.to_owned();
            self.code = None;
            self.servers.clear();
            self.token = Some(token.clone());
            self.desk.account_changed(Event::Linked, Change::Linked { token });
            log(format_args!("drive-in: linked to the account"));
        } else if now >= code.expires || matches!(answer, Err(Trouble::Status(404))) {
            self.code = None;
            self.desk.tell(Event::CodeExpired);
        }
    }

    /// Without a token, the answer is the same as with one that is no longer accepted.
    fn load_servers(&mut self) -> Result<(), Trouble> {
        let token = self.token.as_deref().ok_or(Trouble::Denied)?;
        self.servers = Resource::all(&self.api.resources(token)?).ok_or(Trouble::Garbled)?;
        Ok(())
    }

    fn unlink(&mut self) {
        self.token = None;
        self.servers.clear();
        self.desk.account_changed(Event::Unlinked, Change::Unlinked);
        log(format_args!("drive-in: the account no longer accepts the unit"));
    }

    fn search(&mut self, task: SearchTask) {
        if task.renew {
            self.servers.clear();
        }
        match self.find(&task) {
            Ok(route) => self.desk.found(task, route),
            Err(Miss::Yielded) => self.desk.search_later(&task),
            Err(Miss::Unlinked) => self.unlink(),
            Err(Miss::Failed(why)) => self.desk.not_found(task, why),
        }
    }

    /// Tries the addresses known so far, then those the account knows now.
    fn find(&mut self, task: &SearchTask) -> Result<Route, Miss> {
        let known = self.resource(&task.server).map(|known| known.addresses.clone());
        if let Some(found) = self.try_addresses(task)? {
            return Ok(found);
        }
        self.load_servers().map_err(|trouble| match trouble {
            Trouble::Denied => Miss::Unlinked,
            other => Miss::Failed(other.into()),
        })?;
        let now: Option<&Vec<Address>> = self.resource(&task.server).map(|now| &now.addresses);
        if now == known.as_ref() {
            return Err(Miss::Failed(Failure::ServerUnreachable));
        }
        self.try_addresses(task)?.ok_or(Miss::Failed(Failure::ServerUnreachable))
    }

    fn resource(&self, server: &str) -> Option<&Resource> {
        self.servers.iter().find(|known| known.id == server)
    }

    fn try_addresses(&self, task: &SearchTask) -> Result<Option<Route>, Miss> {
        let Some(known) = self.resource(&task.server) else { return Ok(None) };
        let give_up = || self.desk.search_must_yield(task);
        let Some(address) = race(&self.api, &task.server, &known.addresses, give_up) else {
            return if give_up() { Err(Miss::Yielded) } else { Ok(None) };
        };
        Ok(Some(Route { base: address.base.clone(), token: known.token.clone() }))
    }
}
