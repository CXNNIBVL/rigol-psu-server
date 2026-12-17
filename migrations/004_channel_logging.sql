-- Which channels are written to CSV.
--
-- A row means "log this channel", no row means off. Toggled from the UI, kept
-- here rather than in the config file because it is no safety setting and
-- should survive a restart without anyone editing /etc.

CREATE TABLE channel_logging (
    -- Slot, not serial, matching how claims and bindings are keyed.
    slot    TEXT NOT NULL,
    channel TEXT NOT NULL,
    PRIMARY KEY (slot, channel)
);
