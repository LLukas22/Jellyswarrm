-- Users are hidden from client login screens unless an administrator opts them in.
ALTER TABLE users ADD COLUMN show_on_login_screen BOOLEAN NOT NULL DEFAULT FALSE;
