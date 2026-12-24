-- Whether a repository is public, as last looked up. Runs look it up again;
-- this is for what can't, like the chat command the dashboard shows.
CREATE TABLE repo_visibility (
    repo TEXT PRIMARY KEY,
    public INTEGER NOT NULL
);
