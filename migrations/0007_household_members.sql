-- Feature 022: household members, independent of weekly plans and the profile.
CREATE TABLE household_members (
    id            TEXT PRIMARY KEY NOT NULL,
    display_name  TEXT NOT NULL,
    name_key      TEXT NOT NULL UNIQUE
) STRICT;
