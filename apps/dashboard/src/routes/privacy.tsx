import { createFileRoute } from "@tanstack/react-router";

import { Doc, Section } from "~/features/docs/Doc";
import { SiteFooter, SiteHeader } from "~/features/site/SiteHeader";
import { supportUrl } from "~/lib/links";

import s from "./docs/docs.module.css";

export const Route = createFileRoute("/privacy")({ component: Privacy });

function Privacy() {
  return (
    <div className={s.page}>
      <SiteHeader />
      <main className={s.policy}>
        <Doc
          title="Privacy at Quack"
          lead="Effective December 20, 2026. How the Discord bot and dashboard use your data."
        >
          <Section id="requests" title="Your choices and requests">
            <p>
              To request a copy, correction or deletion of your data, contact the Quack team in the{" "}
              <a href={supportUrl}>support server</a>. Ask for a private conversation before sharing
              your Discord account ID and the server involved. Keep case details out of public
              channels. We may need to verify your identity before acting on a request.
            </p>
            <p>
              Server administrators decide which logging features to enable. There is no individual
              opt-out from server moderation logs. Contact server staff about copies they keep or
              messages posted in their channels.
            </p>
          </Section>
          <Section id="data" title="What Quack receives and why">
            <p>
              Discord sends account and server IDs, names, avatars, membership changes, roles,
              permissions and channel details so Quack can identify members, check access and apply
              server rules. Signing in shares your profile and server list. Quack uses cookies and
              Discord authorization tokens to keep your session secure. Sessions last up to seven
              days.
            </p>
            <p>
              Quack records rules, cases, actions, staff notes, appeals and decisions so staff can
              review what happened and members can appeal. Staff can save message text, surrounding
              messages and files as evidence. When the honeypot is enabled, posting in its
              designated channel can trigger moderation.
            </p>
            <p>
              Servers can enable private support tickets and a server activity log. Quack can read
              ticket messages and file details to make transcripts, and compare messages to report
              edits and deletions. What Quack receives depends on its Discord permissions and
              access. Quack does not use message content to train AI models.
            </p>
          </Section>
          <Section id="access" title="Who can see your data">
            <p>
              Quack sends actions, replies, files and log entries to Discord. Server staff with the
              relevant permissions can review records. Members can see their own case details and
              appeals, and may receive direct messages and ticket transcripts. Anyone with access to
              a destination channel can see messages posted there.
            </p>
            <p>
              Quack uses hosting, database and network providers to run the service. These systems
              process requests, including IP addresses, and operational logs and diagnostics to
              deliver the dashboard, prevent abuse and investigate errors. Quack operators may
              access data for support, security and maintenance.
            </p>
          </Section>
          <Section id="retention" title="How long records stay">
            <p>
              The activity log keeps a temporary message cache for up to 24 hours. Closed ticket
              transcripts and journal entries normally expire after 90 days. Server administrators
              can choose 1 to 365 days. Messages and files already sent to Discord can remain there.
            </p>
            <p>
              Cases, evidence, appeals and moderation logs have no automatic expiry. Voiding a case
              keeps its history for staff review. Leaving a server or deleting a Discord message
              does not automatically erase saved records. Quack stores its database and backups on
              encrypted storage. Backup copies may remain until they rotate out.
            </p>
          </Section>
        </Doc>
      </main>
      <SiteFooter />
    </div>
  );
}
