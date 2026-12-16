ALTER TABLE lyrics ADD COLUMN edition TEXT;

CREATE TABLE lyrics_editions (
  track_id INTEGER NOT NULL REFERENCES tracks (id),
  edition TEXT NOT NULL CHECK (edition IN ('clean', 'explicit')),
  last_lyrics_id INTEGER NOT NULL REFERENCES lyrics (id),
  PRIMARY KEY (track_id, edition)
) WITHOUT ROWID;

DROP TRIGGER set_tracks_last_lyrics_id;

CREATE TRIGGER set_tracks_last_lyrics_id
AFTER INSERT ON lyrics WHEN NEW.edition IS NULL
BEGIN
  UPDATE tracks SET last_lyrics_id = NEW.id WHERE tracks.id = NEW.track_id;
END;

CREATE TRIGGER set_edition_last_lyrics_id
AFTER INSERT ON lyrics WHEN NEW.edition IS NOT NULL
BEGIN
  INSERT INTO lyrics_editions (track_id, edition, last_lyrics_id)
  VALUES (NEW.track_id, NEW.edition, NEW.id)
  ON CONFLICT (track_id, edition) DO UPDATE SET last_lyrics_id = excluded.last_lyrics_id;
END;

CREATE VIEW default_tracks AS
SELECT * FROM tracks
WHERE last_lyrics_id IS NOT NULL
   OR NOT EXISTS (SELECT 1 FROM lyrics_editions WHERE track_id = tracks.id);
