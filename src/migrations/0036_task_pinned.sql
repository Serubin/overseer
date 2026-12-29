-- The commit sr last pinned a jj `workers` task to; NULL in every other mode.
ALTER TABLE task ADD COLUMN pinned_sha TEXT;
