-- Server settings changed from the UI, as plain key / value text.
--
-- Only for things that are no safety setting (today the CSV log interval).
-- Limits stay in the root-owned config file, out of reach of the API.

CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
