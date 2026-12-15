# Linear fixtures

The answers the connector's tests and `scripts/fake-curl.sh` replay; the check-ui steps never
reach Linear. Ids, names and addresses are made up (`example`).

The project files (`project_*.json`, `projects_*.json`) were written by hand from Linear's public
schema (`schema.graphql`: `Project`, `ProjectUpdate`, `ProjectStatus`, `projectCreate`,
`projectUpdate`, `projectDelete`, `projectUnarchive`, `projectUpdateCreate`,
`projectUpdateUpdate`, `projectUpdateArchive`, `projectUpdateUnarchive`), not recorded: there
was no key to record them with. Replace them with recorded answers (personal data removed) when
one is at hand; the tests check the shapes the connector reads, so a recorded one that differs
shows up there.
