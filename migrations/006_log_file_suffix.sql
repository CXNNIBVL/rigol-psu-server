-- A channel can be switched to a file of its own ("New file" in the UI): its
-- rows then go to <slot>_<CH>_<day>_<suffix>.csv instead of the plain day
-- file. The suffix is the UTC start time, HHMMSS, and an optional name,
-- HHMMSS_<name>. NULL is the plain day file.

ALTER TABLE channel_logging ADD COLUMN file_suffix TEXT;
