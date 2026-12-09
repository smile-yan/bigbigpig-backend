-- HTML PPT decks (see `handlers/html_ppts.rs`).
--
-- Each row is one self-contained HTML slide deck, embedded into posts/pages by
-- ID via `<div class="html-ppt" data-ppt-id="ID"></div>` in the markdown body.
-- The frontend fetches `GET /api/html-ppts/{id}` and pages through the deck's
-- `<section>` slides client-side. Deletion is soft (`deleted_at`) following
-- the posts/pages convention; migrations must stay backward-compatible with
-- the previous binary (CREATE TABLE IF NOT EXISTS only).

CREATE TABLE IF NOT EXISTS html_ppts (
    id         BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
    created_at DATETIME(3) DEFAULT NULL,
    updated_at DATETIME(3) DEFAULT NULL,
    deleted_at DATETIME(3) DEFAULT NULL,
    title      VARCHAR(255) NOT NULL,
    content    MEDIUMTEXT,
    PRIMARY KEY (id),
    INDEX idx_html_ppts_deleted_at (deleted_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
