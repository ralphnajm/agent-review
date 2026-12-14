# GitHub response fixtures

The pull fixtures preserve the REST list and GraphQL response shapes, with
fixture-only identities, repository names, timestamps and commit IDs. The UI
fixture substitutes commits from its private git remote for the placeholder
object IDs. The fake curl program supplies HTTP headers for conditional GETs.
