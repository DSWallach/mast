//! The Daily Briefing route: one page entity, retargeted between the Global
//! roll-up and each Space's edition.

use super::*;
use crate::briefing::{BriefingPage, BriefingPageEvent, BriefingTarget};

impl Shell {
    pub(super) fn ensure_briefing_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<BriefingPage> {
        if let Some(page) = &self.briefing_page {
            return page.clone();
        }
        let state = self.state.clone();
        let hosts = self.settings.briefing_trusted_hosts.clone();
        let page = cx.new(|cx| BriefingPage::new(state, BriefingTarget::Global, hosts, cx));
        self.briefing_events = Some(cx.subscribe_in(&page, window, |shell, _, event: &BriefingPageEvent, window, cx| {
            match event {
                BriefingPageEvent::Open(target) => shell.open_briefing(target.clone(), window, cx),
                BriefingPageEvent::OpenArtifact(url) => {
                    shell.open_artifact_link(url, window, cx);
                }
                BriefingPageEvent::TrustHost(host) => {
                    if crate::briefing::links::trust(&mut shell.settings.briefing_trusted_hosts, host) {
                        shell.schedule_save(cx);
                    }
                }
                BriefingPageEvent::OpenRunHistory { task_id, device_id } => {
                    shell.open_scheduled_task_history(task_id.clone(), device_id.clone(), cx)
                }
            }
        }));
        self.briefing_page = Some(page.clone());
        page
    }

    /// Open a briefing (today's edition) and record it in the back/forward history.
    pub(crate) fn open_briefing(&mut self, target: BriefingTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overview_overlay(cx);
        self.route = Route::Briefing;
        self.nav.push(NavEntry::Briefing(target.clone()));
        let page = self.ensure_briefing_page(window, cx);
        let hosts = self.settings.briefing_trusted_hosts.clone();
        page.update(cx, |p, cx| {
            p.set_trusted_hosts(hosts);
            p.show(target, cx);
        });
        cx.notify();
    }
}
