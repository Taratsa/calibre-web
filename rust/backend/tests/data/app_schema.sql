CREATE TABLE archived_book (
	id INTEGER NOT NULL, 
	user_id INTEGER, 
	book_id INTEGER, 
	is_archived BOOLEAN, 
	last_modified DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE audit_log (
	id INTEGER NOT NULL, 
	user_id INTEGER NOT NULL, 
	action VARCHAR(64) NOT NULL, 
	resource_type VARCHAR(64) NOT NULL, 
	resource_id VARCHAR(128), 
	details VARCHAR(4096), 
	ip_address VARCHAR(45), 
	created DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE book_read_link (
	id INTEGER NOT NULL, 
	book_id INTEGER, 
	user_id INTEGER, 
	read_status INTEGER NOT NULL, 
	last_modified DATETIME, 
	last_time_started_reading DATETIME, 
	times_started_reading INTEGER NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE book_shelf_link (
	id INTEGER NOT NULL, 
	book_id INTEGER, 
	"order" INTEGER, 
	shelf INTEGER, 
	date_added DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(shelf) REFERENCES shelf (id)
);
CREATE TABLE bookmark (
	id INTEGER NOT NULL, 
	user_id INTEGER, 
	book_id INTEGER, 
	format VARCHAR COLLATE "NOCASE", 
	bookmark_key VARCHAR, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE dismissed_duplicate_group (
	id INTEGER NOT NULL, 
	user_id INTEGER, 
	group_hash VARCHAR(32), 
	dismissed_at DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE dismissed_duplicate_groups (
	id INTEGER NOT NULL, 
	user_id INTEGER NOT NULL, 
	group_hash VARCHAR(32) NOT NULL, 
	dismissed_at DATETIME, 
	PRIMARY KEY (id), 
	CONSTRAINT unique_user_duplicate_dismissed UNIQUE (user_id, group_hash), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE downloads (
	id INTEGER NOT NULL, 
	book_id INTEGER, 
	user_id INTEGER, hit_count INTEGER NOT NULL DEFAULT 1, last_hit DATETIME NOT NULL DEFAULT '1970-01-01 00:00:00', 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE duplicate_book_key (
	book_id INTEGER NOT NULL, 
	normalized_title VARCHAR, 
	normalized_author VARCHAR, 
	normalized_language VARCHAR, 
	normalized_series VARCHAR, 
	normalized_publisher VARCHAR, 
	format_signature VARCHAR, 
	duplicate_key VARCHAR(64), 
	criteria_fingerprint VARCHAR(64), 
	updated_at DATETIME, 
	PRIMARY KEY (book_id)
);
CREATE TABLE duplicate_index_cache (
	id INTEGER NOT NULL, 
	scan_timestamp DATETIME, 
	duplicate_groups_json JSON, 
	total_count INTEGER, 
	scan_pending BOOLEAN, 
	last_scanned_book_id INTEGER, 
	scan_duration_seconds FLOAT, 
	scan_method_used VARCHAR(16), 
	criteria_fingerprint VARCHAR(64), 
	max_book_id INTEGER, 
	PRIMARY KEY (id)
);
CREATE TABLE duplicate_settings (
	id INTEGER NOT NULL, 
	detection_enabled BOOLEAN, 
	use_title BOOLEAN, 
	use_author BOOLEAN, 
	use_language BOOLEAN, 
	use_series BOOLEAN, 
	use_publisher BOOLEAN, 
	use_format BOOLEAN, 
	scan_method VARCHAR(16), 
	schedule_enabled BOOLEAN, 
	schedule_cron VARCHAR(64), 
	auto_resolve_enabled BOOLEAN, 
	auto_resolve_strategy VARCHAR(32), 
	auto_resolve_cooldown_minutes INTEGER, 
	format_priority JSON, 
	created_at DATETIME, 
	updated_at DATETIME, 
	PRIMARY KEY (id)
);
CREATE TABLE flask_dance_oauth (
	provider_user_id VARCHAR(256), 
	user_id INTEGER, 
	id INTEGER NOT NULL, 
	provider VARCHAR(50) NOT NULL, 
	created_at DATETIME NOT NULL, 
	token JSON NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE flask_settings (
	id INTEGER NOT NULL, 
	flask_session_key BLOB, 
	PRIMARY KEY (id)
);
CREATE TABLE hardcover_book_blacklist (
	id INTEGER NOT NULL, 
	book_id INTEGER NOT NULL, 
	blacklist_annotations BOOLEAN, 
	blacklist_reading_progress BOOLEAN, 
	PRIMARY KEY (id), 
	UNIQUE (book_id)
);
CREATE TABLE hardcover_match_queue (
	id INTEGER NOT NULL, 
	book_id INTEGER NOT NULL, 
	book_title VARCHAR NOT NULL, 
	book_authors VARCHAR NOT NULL, 
	search_query VARCHAR NOT NULL, 
	hardcover_results VARCHAR NOT NULL, 
	confidence_scores VARCHAR NOT NULL, 
	created_at VARCHAR NOT NULL, 
	reviewed INTEGER NOT NULL, 
	selected_result_id VARCHAR, 
	review_action VARCHAR, 
	reviewed_at VARCHAR, 
	reviewed_by VARCHAR, 
	PRIMARY KEY (id)
);
CREATE TABLE hidden_magic_shelf_templates (
	id INTEGER NOT NULL, 
	user_id INTEGER NOT NULL, 
	template_key VARCHAR, 
	shelf_id INTEGER, 
	hidden_at DATETIME, 
	PRIMARY KEY (id), 
	CONSTRAINT unique_user_template_hidden UNIQUE (user_id, template_key), 
	CONSTRAINT unique_user_shelf_hidden UNIQUE (user_id, shelf_id), 
	FOREIGN KEY(user_id) REFERENCES user (id), 
	FOREIGN KEY(shelf_id) REFERENCES magic_shelf (id)
);
CREATE TABLE kobo_annotation_sync (
	id INTEGER NOT NULL, 
	user_id INTEGER NOT NULL, 
	annotation_id VARCHAR NOT NULL, 
	book_id INTEGER NOT NULL, 
	synced_to_hardcover BOOLEAN, 
	hardcover_journal_id INTEGER, 
	created_at DATETIME, 
	last_synced DATETIME, 
	highlighted_text VARCHAR, 
	highlight_color VARCHAR, 
	note_text VARCHAR, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE kobo_bookmark (
	id INTEGER NOT NULL, 
	kobo_reading_state_id INTEGER, 
	last_modified DATETIME, 
	location_source VARCHAR, 
	location_type VARCHAR, 
	location_value VARCHAR, 
	progress_percent FLOAT, 
	content_source_progress_percent FLOAT, 
	PRIMARY KEY (id), 
	FOREIGN KEY(kobo_reading_state_id) REFERENCES kobo_reading_state (id)
);
CREATE TABLE kobo_reading_state (
	id INTEGER NOT NULL, 
	user_id INTEGER, 
	book_id INTEGER, 
	last_modified DATETIME, 
	priority_timestamp DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE kobo_statistics (
	id INTEGER NOT NULL, 
	kobo_reading_state_id INTEGER, 
	last_modified DATETIME, 
	remaining_time_minutes INTEGER, 
	spent_reading_minutes INTEGER, 
	PRIMARY KEY (id), 
	FOREIGN KEY(kobo_reading_state_id) REFERENCES kobo_reading_state (id)
);
CREATE TABLE kobo_synced_books (
	id INTEGER NOT NULL, 
	user_id INTEGER, 
	book_id INTEGER, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE kosync_progress (
	id INTEGER NOT NULL, 
	user_id INTEGER NOT NULL, 
	document VARCHAR NOT NULL, 
	progress VARCHAR NOT NULL, 
	percentage FLOAT NOT NULL, 
	device VARCHAR NOT NULL, 
	device_id VARCHAR, 
	timestamp TIMESTAMP, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id) ON DELETE CASCADE
);
CREATE TABLE magic_shelf (
	id INTEGER NOT NULL, 
	uuid VARCHAR, 
	name VARCHAR, 
	is_public INTEGER, 
	is_system BOOLEAN, 
	user_id INTEGER, 
	icon VARCHAR, 
	rules JSON, 
	kobo_sync BOOLEAN, 
	created DATETIME, 
	last_modified DATETIME, 
	PRIMARY KEY (id), 
	CONSTRAINT unique_user_system_shelf_name UNIQUE (user_id, name, is_system), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE magic_shelf_cache (
	id INTEGER NOT NULL, 
	shelf_id INTEGER, 
	user_id INTEGER, 
	sort_param VARCHAR, 
	book_ids JSON, 
	total_count INTEGER, 
	created_at DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(shelf_id) REFERENCES magic_shelf (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE "oauthProvider" (
	id INTEGER NOT NULL, 
	provider_name VARCHAR, 
	oauth_client_id VARCHAR, 
	oauth_client_secret VARCHAR, 
	active BOOLEAN, 'oauth_base_url' String DEFAULT NULL, 'oauth_authorize_url' String DEFAULT NULL, 'oauth_token_url' String DEFAULT NULL, 'oauth_userinfo_url' String DEFAULT NULL, 'oauth_admin_group' String DEFAULT NULL, 'metadata_url' String DEFAULT NULL, 'scope' String DEFAULT 'openid profile email', 'username_mapper' String DEFAULT 'preferred_username', 'email_mapper' String DEFAULT 'email', 'login_button' String DEFAULT 'OpenID Connect', 
	PRIMARY KEY (id)
);
CREATE TABLE registration (
	id INTEGER NOT NULL, 
	domain VARCHAR, 
	allow INTEGER, 
	PRIMARY KEY (id)
);
CREATE TABLE remote_auth_token (
	id INTEGER NOT NULL, 
	auth_token VARCHAR, 
	user_id INTEGER, 
	verified BOOLEAN, 
	expiration DATETIME, 
	token_type INTEGER, 
	PRIMARY KEY (id), 
	UNIQUE (auth_token), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE settings (
	id INTEGER NOT NULL, 
	mail_server VARCHAR, 
	mail_port INTEGER, 
	mail_use_ssl SMALLINT, 
	mail_login VARCHAR, 
	mail_password_e VARCHAR, 
	mail_password VARCHAR, 
	mail_from VARCHAR, 
	mail_size INTEGER, 
	mail_server_type SMALLINT, 
	mail_gmail_token JSON, 
	config_calibre_dir VARCHAR, 
	config_calibre_uuid VARCHAR, 
	config_port INTEGER, 
	config_external_port INTEGER, 
	config_certfile VARCHAR, 
	config_keyfile VARCHAR, 
	config_trustedhosts VARCHAR, 
	config_calibre_web_title VARCHAR, 
	config_books_per_page INTEGER, 
	config_random_books INTEGER, 
	config_authors_max INTEGER, 
	config_read_column INTEGER, 
	config_title_regex VARCHAR, 
	config_theme INTEGER, 
	config_log_level SMALLINT, 
	config_logfile VARCHAR, 
	config_access_log SMALLINT, 
	config_access_logfile VARCHAR, 
	config_uploading SMALLINT, 
	config_anonbrowse SMALLINT, 
	config_public_reg SMALLINT, 
	config_remote_login BOOLEAN, 
	config_kobo_sync BOOLEAN, 
	config_default_role SMALLINT, 
	config_default_show SMALLINT, 
	config_default_language VARCHAR(3), 
	config_default_locale VARCHAR(2), 
	config_columns_to_ignore VARCHAR, 
	config_denied_tags VARCHAR, 
	config_allowed_tags VARCHAR, 
	config_restricted_column SMALLINT, 
	config_denied_column_value VARCHAR, 
	config_allowed_column_value VARCHAR, 
	config_use_google_drive BOOLEAN, 
	config_google_drive_folder VARCHAR, 
	config_google_drive_watch_changes_response JSON, 
	config_use_goodreads BOOLEAN, 
	config_goodreads_api_key VARCHAR, 
	config_goodreads_api_secret_e VARCHAR, 
	config_goodreads_api_secret VARCHAR, 
	config_register_email BOOLEAN, 
	config_login_type INTEGER, 
	config_kobo_proxy BOOLEAN, 
	config_ldap_provider_url VARCHAR, 
	config_ldap_port SMALLINT, 
	config_ldap_authentication SMALLINT, 
	config_ldap_serv_username VARCHAR, 
	config_ldap_serv_password_e VARCHAR, 
	config_ldap_serv_password VARCHAR, 
	config_ldap_encryption SMALLINT, 
	config_ldap_cacert_path VARCHAR, 
	config_ldap_cert_path VARCHAR, 
	config_ldap_key_path VARCHAR, 
	config_ldap_dn VARCHAR, 
	config_ldap_user_object VARCHAR, 
	config_ldap_member_user_object VARCHAR, 
	config_ldap_openldap BOOLEAN, 
	config_ldap_group_object_filter VARCHAR, 
	config_ldap_group_members_field VARCHAR, 
	config_ldap_group_name VARCHAR, 
	config_kepubifypath VARCHAR, 
	config_converterpath VARCHAR, 
	config_calibre VARCHAR, 
	config_rarfile_location VARCHAR, 
	config_upload_formats VARCHAR, 
	config_unicode_filename BOOLEAN, 
	config_updatechannel INTEGER, 
	config_reverse_proxy_login_header_name VARCHAR, 
	config_allow_reverse_proxy_header_login BOOLEAN, 
	schedule_start_time INTEGER, 
	schedule_duration INTEGER, 
	schedule_generate_book_covers BOOLEAN, 
	schedule_generate_series_covers BOOLEAN, 
	schedule_reconnect BOOLEAN, 
	schedule_metadata_backup BOOLEAN, 
	config_password_policy BOOLEAN, 
	config_password_min_length INTEGER, 
	config_password_number BOOLEAN, 
	config_password_lower BOOLEAN, 
	config_password_upper BOOLEAN, 
	config_password_special BOOLEAN, 
	config_session INTEGER, 
	config_ratelimiter BOOLEAN, `config_calibre_split` BOOLEAN DEFAULT 0, `config_calibre_split_dir` VARCHAR, `config_binariesdir` VARCHAR, `config_embed_metadata` BOOLEAN DEFAULT 1, `config_password_character` BOOLEAN DEFAULT 1, `config_limiter_uri` VARCHAR DEFAULT ``, `config_limiter_options` VARCHAR DEFAULT ``, `config_check_extensions` BOOLEAN DEFAULT 1, `config_googlebooks_api_key` VARCHAR DEFAULT ``, 'config_oauth_redirect_host' String DEFAULT '', 'config_reverse_proxy_auto_create_users' Boolean DEFAULT 0, 'config_ldap_auto_create_users' Boolean DEFAULT 1, `config_use_https` BOOLEAN DEFAULT 0, `config_kobo_sync_magic_shelves` BOOLEAN DEFAULT 0, `config_hardcover_sync` BOOLEAN DEFAULT 0, `config_hardcover_annotations_sync` BOOLEAN DEFAULT 0, `config_hardcover_token` VARCHAR DEFAULT NULL, `config_disable_standard_login` BOOLEAN DEFAULT 0, `config_enable_oauth_group_admin_management` BOOLEAN DEFAULT 1, config_frontend_rebuild_token VARCHAR DEFAULT '', `schedule_ocr_scan` BOOLEAN DEFAULT 0, 
	PRIMARY KEY (id)
);
CREATE TABLE shelf (
	id INTEGER NOT NULL, 
	uuid VARCHAR, 
	name VARCHAR, 
	is_public INTEGER, 
	user_id INTEGER, 
	kobo_sync BOOLEAN, 
	created DATETIME, 
	last_modified DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE shelf_archive (
	id INTEGER NOT NULL, 
	uuid VARCHAR, 
	user_id INTEGER, 
	last_modified DATETIME, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
CREATE TABLE test2 (id int);
CREATE TABLE thumbnail (
	id INTEGER NOT NULL, 
	entity_id INTEGER, 
	uuid VARCHAR, 
	format VARCHAR, 
	type SMALLINT, 
	resolution SMALLINT, 
	filename VARCHAR, 
	generated_at DATETIME, 
	expiration DATETIME, 
	PRIMARY KEY (id), 
	UNIQUE (uuid)
);
CREATE TABLE user (
	id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, 
	name VARCHAR(64), 
	email VARCHAR(120), 
	role SMALLINT, 
	password VARCHAR, 
	kindle_mail VARCHAR(120), 
	locale VARCHAR(2), 
	sidebar_view INTEGER, 
	default_language VARCHAR(3), 
	denied_tags VARCHAR, 
	allowed_tags VARCHAR, 
	denied_column_value VARCHAR, 
	allowed_column_value VARCHAR, 
	view_settings JSON, 
	kobo_only_shelves_sync INTEGER, 'hardcover_token' String, 'theme' Integer DEFAULT 0, 'auto_send_enabled' Boolean DEFAULT 0, 'allow_additional_ereader_emails' Boolean DEFAULT 1, 'kindle_mail_subject' String DEFAULT '', twofa_secret TEXT, twofa_last_step INTEGER, twofa_recovery TEXT, twofa_enabled_at TEXT, 
	UNIQUE (name), 
	UNIQUE (email)
);
CREATE TABLE user_session (
	id INTEGER NOT NULL, 
	user_id INTEGER, 
	session_key VARCHAR, 'random' String, 'expiry' Integer, 
	PRIMARY KEY (id), 
	FOREIGN KEY(user_id) REFERENCES user (id)
);
