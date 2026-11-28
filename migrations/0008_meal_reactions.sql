-- Feature 023: one member's like or dislike of one stored meal occurrence.
CREATE TABLE meal_reactions (
    meal_id    TEXT NOT NULL REFERENCES meals (id) ON DELETE CASCADE,
    member_id  TEXT NOT NULL REFERENCES household_members (id) ON DELETE CASCADE,
    value      TEXT NOT NULL CHECK (value IN ('like', 'dislike')),
    PRIMARY KEY (meal_id, member_id)
) STRICT;

CREATE INDEX meal_reactions_member_id ON meal_reactions (member_id);
