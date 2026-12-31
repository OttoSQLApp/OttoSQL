-- The made-up shop of postgres.sql, for MySQL and MariaDB alike.
CREATE TABLE customers (
    id bigint unsigned NOT NULL AUTO_INCREMENT PRIMARY KEY,
    name varchar(120) NOT NULL COMMENT 'As they write it',
    email varchar(190) UNIQUE,
    plan enum('starter', 'growth', 'scale') NOT NULL DEFAULT 'starter',
    perks set('early', 'support', 'beta'),
    signed_up timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_seen datetime(3),
    born date,
    calls_at time,
    since year,
    mrr decimal(10, 2) DEFAULT 0,
    score double,
    ratio float,
    active tinyint(1) NOT NULL DEFAULT 1,
    flags bit(5),
    profile json,
    avatar varbinary(16),
    photo blob,
    notes text,
    referred_by bigint unsigned,
    KEY customers_by_plan (plan, signed_up),
    CONSTRAINT customers_referred_by FOREIGN KEY (referred_by) REFERENCES customers (id) ON DELETE SET NULL,
    CONSTRAINT customers_pay CHECK (mrr >= 0)
) COMMENT 'Who buys';

CREATE TABLE products (
    sku varchar(20) PRIMARY KEY,
    name varchar(80) NOT NULL,
    price decimal(8, 2) NOT NULL,
    with_tax decimal(10, 2) GENERATED ALWAYS AS (price * 1.2) STORED
);

-- A name that has to be quoted, a key of two columns, and one that points at two tables.
CREATE TABLE `Order Items` (
    `order` int NOT NULL,
    line smallint NOT NULL,
    customer_id bigint unsigned NOT NULL,
    sku varchar(20) NOT NULL,
    quantity int NOT NULL DEFAULT 1,
    PRIMARY KEY (`order`, line),
    CONSTRAINT items_customer FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE,
    CONSTRAINT items_product FOREIGN KEY (sku) REFERENCES products (sku) ON UPDATE CASCADE,
    CONSTRAINT `some of it` CHECK (quantity > 0)
);

-- No primary key.
CREATE TABLE visits (at datetime, page varchar(200), took_ms int);

CREATE VIEW paying AS SELECT id, name, mrr FROM customers WHERE mrr > 0;

CREATE FUNCTION with_vat(price decimal(10, 2)) RETURNS decimal(12, 4) DETERMINISTIC RETURN price * 1.2;
CREATE PROCEDURE forget_visits(IN up_to datetime) DELETE FROM visits WHERE at < up_to;
CREATE TRIGGER customers_tidy_email BEFORE INSERT ON customers FOR EACH ROW SET NEW.email = LOWER(NEW.email);

INSERT INTO customers (id, name, email, plan, perks, last_seen, born, calls_at, since, mrr, score, ratio, flags,
                       profile, avatar, photo, notes, referred_by)
VALUES
    (1, 'Zoë "Zed" O''Neill', 'Zoe@Example.com', 'growth', 'early,beta', '2026-02-28 23:59:59.123', '1990-02-28',
     '09:30', 2026, 79.19, 0.1, 1.5, b'10101', '{"seats": 3, "note": "a \\"b\\""}', x'00ff10', x'89504e47',
     REPEAT('Long note. ', 200), NULL),
    (2, 'Ünal', NULL, 'starter', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, '', 1),
    (3, '李雷', 'li@example.com', 'scale', '', '1999-12-31 00:00:00', '1000-01-01', '-838:59:59', 1901,
     99999999.99, -1e308, 0, b'0', '[]', '', '', 'two\nlines\t', 1);
INSERT INTO products (sku, name, price) VALUES ('A-1', 'Anvil', 99.50), ('B/2', 'Bolt', 0.05);
INSERT INTO `Order Items` VALUES (1, 1, 1, 'A-1', 1), (1, 2, 1, 'B/2', 400), (2, 1, 3, 'B/2', 8);
INSERT INTO visits VALUES (NOW(), '/', 12), (NOW(), '/', 12), (NULL, NULL, NULL);
