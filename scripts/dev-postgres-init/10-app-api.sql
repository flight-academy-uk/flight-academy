-- Local development only. Runs once, when the dev compose stack creates
-- an empty data directory. `serve` connects as app_api, an ordinary role
-- that row-level security applies to; the migrations create it without a
-- login, and leave login attributes to the operator. The dev stack uses
-- trust authentication on a loopback port, so no password is set.
CREATE ROLE app_api LOGIN;
