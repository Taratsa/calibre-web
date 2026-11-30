#  This file is part of the Calibre-Web (https://github.com/janeczku/calibre-web)
#    Copyright (C) 2018-2019 OzzieIsaacs, cervinko, jkrehm, bodybybuddha, ok11,
#                            andy29485, idalin, Kyosfonica, wuqi, Kennyl, lemmsh,
#                            falgh1, grunjol, csitko, ytils, xybydy, trasba, vrabe,
#                            ruben-herold, marblepebble, JackED42, SiphonSquirrel,
#                            apetresc, nanu-c, mutschler, GammaC0de, vuolter
#
#  This program is free software: you can redistribute it and/or modify
#  it under the terms of the GNU General Public License as published by
#  the Free Software Foundation, either version 3 of the License, or
#  (at your option) any later version.
#
#  This program is distributed in the hope that it will be useful,
#  but WITHOUT ANY WARRANTY; without even the implied warranty of
#  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
#  GNU General Public License for more details.
#
#  You should have received a copy of the GNU General Public License
#  along with this program. If not, see <http://www.gnu.org/licenses/>.

import json
import operator
import os
import re
import string
import sys
import time
from datetime import datetime, timedelta
from datetime import time as datetime_time
from functools import wraps

from flask import Blueprint, abort, g, jsonify, make_response, redirect, request, url_for
from flask_babel import format_datetime, format_time, format_timedelta
from flask_babel import gettext as _
from markupsafe import Markup
from sqlalchemy.sql.expression import func

from . import (
    calibre_db,
    cli_param,
    config,
    constants,
    helper,
    logger,
    schedule,
    services,
    ub,
    updater_thread,
    web_server,
)
from .cw_login import current_user
from .gdriveutils import gdrive_support
from .render_template import render_title_template
from .services.worker import WorkerThread
from .string_helper import strip_whitespaces
from .usermanagement import user_login_required

log = logger.create()

feature_support = {
    "ldap": bool(services.ldap),
    "goodreads": bool(services.goodreads_support),
    "kobo": bool(services.kobo),
    "updater": constants.UPDATER_AVAILABLE,
    "gmail": bool(services.gmail),
    "scheduler": schedule.use_APScheduler,
    "gdrive": gdrive_support,
}

try:
    import rarfile  # noqa: F401  # pylint: disable=unused-import  # pyright: ignore[reportMissingImports]

    feature_support["rar"] = True
except (ImportError, SyntaxError):
    feature_support["rar"] = False

try:
    from .oauth_bb import oauth_check, oauthblueprints

    feature_support["oauth"] = True
except ImportError as err:
    log.debug("Cannot import Flask-Dance, login with Oauth will not work: %s", err)
    feature_support["oauth"] = False
    oauthblueprints = []
    oauth_check = {}

admi = Blueprint("admin", __name__)


def admin_required(f):
    """
    Checks if current_user.role == 1
    """

    @wraps(f)
    def inner(*args, **kwargs):
        if current_user.role_admin():
            return f(*args, **kwargs)
        abort(403)

    return inner


@admi.before_app_request
def before_request():
    # try:
    # if not ub.check_user_session(current_user.id,
    #                             flask_session.get('_id')) and 'opds' not in request.path \
    #  and config.config_session == 1:
    #    logout_user()
    # except AttributeError:
    #    pass    # ? fails on requesting /ajax/emailstat during restart ?
    g.constants = constants
    g.google_site_verification = os.getenv("GOOGLE_SITE_VERIFICATION", "")
    g.allow_registration = config.config_public_reg
    g.allow_anonymous = config.config_anonbrowse
    g.allow_upload = config.config_uploading
    g.current_theme = config.config_theme
    g.config_authors_max = config.config_authors_max
    if (
        "/static/" not in request.path
        and not config.db_configured
        and request.endpoint
        not in (
            "admin.ajax_db_config",
            "web.login",
            "web.login_post",
            "web.logout",
            "admin.load_dialogtexts",
            "admin.ajax_pathchooser",
        )
    ):
        return redirect("/admin/dbconfig")


@admi.route("/admin")
@admi.route("/admin/")
@user_login_required
def admin_root():
    # Stock Calibre-Web had no page here (a commented-out route answered 403); the dashboard is /admin/view.
    # Anyone else gets a short page listing what their roles allow, not a bare 403.
    if current_user.role_admin():
        return redirect(url_for("admin.admin"))
    return render_title_template("plain_admin_limited.html", title=_("Administration"), page="admin")


@admi.route("/shutdown", methods=["POST"])
@user_login_required
@admin_required
def shutdown():
    task = request.get_json().get("parameter", -1)
    show_text = {}
    if task in (0, 1):  # valid commandos received
        # close all database connections
        ub.dispose()

        if task == 0:
            show_text["text"] = _("Server restarted, please reload page.")
            action_text = "restart"
        else:
            show_text["text"] = _("Performing Server shutdown, please close window.")
            action_text = "shutdown"
        ub.create_audit_log_entry(
            user_id=current_user.id,
            action=action_text,
            resource_id="",
            details=f"Server {action_text} initiated",
            ip_address=helper.get_client_ip(),
        )
        # stop gevent/tornado server
        web_server.stop(task == 0)
        return json.dumps(show_text)

    if task == 2:
        log.warning("reconnecting to calibre database")
        calibre_db.reconnect_db(config, ub.app_DB_path)
        show_text["text"] = _("Success! Database Reconnected")
        return json.dumps(show_text)

    show_text["text"] = _("Unknown command")
    return json.dumps(show_text), 400


@admi.route("/metadata_backup", methods=["POST"])
@user_login_required
@admin_required
def queue_metadata_backup():
    show_text = {}
    log.warning("Queuing all books for metadata backup")
    helper.set_all_metadata_dirty()
    show_text["text"] = _("Success! Books queued for Metadata Backup, please check Tasks for result")
    return json.dumps(show_text)


# method is available without login and not protected by CSRF to make it easy reachable, is per default switched off
# needed for docker applications, as changes on metadata.db from host are not visible to application
@admi.route("/reconnect", methods=["GET"])
def reconnect():
    if cli_param.reconnect_enable:
        calibre_db.reconnect_db(config, ub.app_DB_path)
        return json.dumps({})
    else:
        log.debug("'/reconnect' was accessed but is not enabled")
        abort(404)


@admi.route("/ajax/updateThumbnails", methods=["POST"])
@user_login_required
@admin_required
def update_thumbnails():
    content = config.get_scheduled_task_settings()
    if content["schedule_generate_book_covers"]:
        log.info("Update of Cover cache requested")
        helper.update_thumbnail_cache()
    return ""


@admi.route("/ocr/scan", methods=["POST"])
@user_login_required
@admin_required
def queue_ocr_scan():
    from .tasks.ocr_scan import TaskOcrScan

    task = TaskOcrScan(trigger_type="manual")
    WorkerThread.add(current_user.name, task, hidden=False)
    return jsonify({"success": True, "message": _("OCR scan queued"), "task_id": str(task.id)})


@admi.route("/analysis/run", methods=["POST"])
@user_login_required
@admin_required
def queue_text_analysis():
    from .tasks.text_analysis import TaskTextAnalysis

    task = TaskTextAnalysis()
    WorkerThread.add(current_user.name, task, hidden=False)
    return jsonify({"success": True, "message": _("Text analysis queued"), "task_id": str(task.id)})


@admi.route("/sentiment/run", methods=["POST"])
@user_login_required
@admin_required
def queue_sentence_tone():
    from .tasks.sentiment import TaskSentenceTone

    task = TaskSentenceTone()
    WorkerThread.add(current_user.name, task, hidden=False)
    return jsonify({"success": True, "message": _("Sentence tone queued"), "task_id": str(task.id)})


@admi.route("/sentiment/book/<int:book_id>", methods=["POST"])
@user_login_required
@admin_required
def queue_book_tone(book_id):
    from .tasks.sentiment import TaskSentenceTone

    task = TaskSentenceTone(book_ids=[book_id])
    WorkerThread.add(current_user.name, task, hidden=True)
    return jsonify({"success": True, "message": _("Sentence tone queued for this book"), "task_id": str(task.id)})


@admi.route("/admin/view")
@user_login_required
@admin_required
def admin():
    version = updater_thread.get_current_version_info()
    if version is False:
        commit = _("Unknown")
    else:
        if "datetime" in version:
            commit = version["datetime"]

            tz = timedelta(seconds=time.timezone if (time.localtime().tm_isdst == 0) else time.altzone)
            form_date = datetime.strptime(commit[:19], "%Y-%m-%dT%H:%M:%S")
            if len(commit) > 19:  # check if string has timezone
                if commit[19] == "+":
                    form_date -= timedelta(hours=int(commit[20:22]), minutes=int(commit[23:]))
                elif commit[19] == "-":
                    form_date += timedelta(hours=int(commit[20:22]), minutes=int(commit[23:]))
            commit = format_datetime(form_date - tz, format="short")
        else:
            commit = version["version"].replace("b", " Beta")

    all_user = ub.session.query(ub.User).all()
    # downloads.count() in the template counts rows (= distinct books), not
    # downloads. Sum hit_count per user so the "Downloads" column shows actual
    # download volume.
    download_sums = dict(
        ub.session.query(ub.Downloads.user_id, func.sum(func.coalesce(ub.Downloads.hit_count, 1)))
        .group_by(ub.Downloads.user_id)
        .all()
    )
    # email_settings = mail_config.get_mail_settings()
    schedule_time = format_time(datetime_time(hour=config.schedule_start_time), format="short")
    t = timedelta(hours=config.schedule_duration // 60, minutes=config.schedule_duration % 60)
    schedule_duration = format_timedelta(t, threshold=0.99)

    return render_title_template(
        "plain_admin.html",
        allUser=all_user,
        downloadSums=download_sums,
        config=config,
        commit=commit,
        feature_support=feature_support,
        schedule_time=schedule_time,
        schedule_duration=schedule_duration,
        title=_("Admin page"),
        page="admin",
    )


@admi.route("/admin/alive", methods=["GET"])
@user_login_required
@admin_required
def calibreweb_alive():
    return "", 200


@admi.route("/ajax/loaddialogtexts/<element_id>", methods=["POST"])
@user_login_required
def load_dialogtexts(element_id):
    texts = {"header": "", "main": "", "valid": 1}
    if element_id == "config_delete_kobo_token":
        texts["main"] = _("Do you really want to delete the Kobo Token?")
    elif element_id == "btndeletedomain":
        texts["main"] = _("Do you really want to delete this domain?")
    elif element_id == "btndeluser":
        texts["main"] = _("Do you really want to delete this user?")
    elif element_id == "btndelbook":
        texts["main"] = _("Do you really want to delete this book?")
    elif element_id == "delete_shelf":
        texts["main"] = _("Are you sure you want to delete this shelf?")
    elif element_id == "select_locale":
        texts["main"] = _("Are you sure you want to change locales of selected user(s)?")
    elif element_id == "select_default_language":
        texts["main"] = _("Are you sure you want to change visible book languages for selected user(s)?")
    elif element_id == "role":
        texts["main"] = _("Are you sure you want to change the selected role for the selected user(s)?")
    elif element_id == "archive_books":
        texts["main"] = _("Are you sure you want to change the archive status for the selected book(s)?")
    elif element_id == "read_books":
        texts["main"] = _("Are you sure you want to change the read status for the selected book(s)?")
    elif element_id == "restrictions":
        texts["main"] = _("Are you sure you want to change the selected restrictions for the selected user(s)?")
    elif element_id == "sidebar_view":
        texts["main"] = _(
            "Are you sure you want to change the selected visibility restrictions for the selected user(s)?"
        )
    elif element_id == "kobo_only_shelves_sync":
        texts["main"] = _("Are you sure you want to change shelf sync behavior for the selected user(s)?")
    elif element_id == "db_submit":
        texts["main"] = _("Are you sure you want to change Calibre library location?")
    elif element_id == "admin_refresh_cover_cache":
        texts["main"] = _(
            "Calibre-Web will search for updated Covers and update Cover Thumbnails, this may take a while?"
        )
    elif element_id == "btnfullsync":
        texts["main"] = _(
            "Are you sure you want delete Calibre-Web's sync database to force a full sync with your Kobo Reader?"
        )
    return json.dumps(texts)


@admi.route("/ajax/fullsync", methods=["POST"])
@user_login_required
def ajax_self_fullsync():
    return do_full_kobo_sync(current_user.id)


@admi.route("/ajax/fullsync/<int:userid>", methods=["POST"])
@user_login_required
@admin_required
def ajax_fullsync(userid):
    return do_full_kobo_sync(userid)


@admi.route("/ajax/pathchooser/")
@user_login_required
@admin_required
def ajax_pathchooser():
    return pathchooser()


def do_full_kobo_sync(userid):
    count = ub.session.query(ub.KoboSyncedBooks).filter(userid == ub.KoboSyncedBooks.user_id).delete()
    message = _("{} sync entries deleted").format(count)
    ub.session_commit(message)
    return make_response(jsonify(type="success", message=message))


def get_drives(current):
    drive_letters = []
    for d in string.ascii_uppercase:
        if os.path.exists(f"{d}:") and current[0].lower() != d.lower():
            drive = f"{d}:\\"
            data = {"name": drive, "fullpath": drive, "type": "dir", "size": "", "sort": "_" + drive.lower()}
            drive_letters.append(data)
    return drive_letters


def pathchooser():
    browse_for = "folder"
    folder_only = request.args.get("folder", False) == "true"
    file_filter = request.args.get("filter", "")
    path = os.path.normpath(request.args.get("path", ""))

    if os.path.isfile(path):
        old_file = path
        path = os.path.dirname(path)
    else:
        old_file = ""

    absolute = False

    if os.path.isdir(path):
        cwd = os.path.realpath(path)
        absolute = True
    else:
        cwd = os.getcwd()

    cwd = os.path.normpath(os.path.realpath(cwd))
    parent_dir = os.path.dirname(cwd)
    if not absolute:
        if os.path.realpath(cwd) == os.path.realpath("/"):
            cwd = os.path.relpath(cwd)
        else:
            cwd = os.path.relpath(cwd) + os.path.sep
        parent_dir = os.path.relpath(parent_dir) + os.path.sep

    files = []
    if os.path.realpath(cwd) == os.path.realpath("/") or (
        sys.platform == "win32" and os.path.realpath(cwd)[1:] == os.path.realpath("/")[1:]
    ):
        # we are in root
        parent_dir = ""
        if sys.platform == "win32":
            files = get_drives(cwd)

    try:
        folders = os.listdir(cwd)
    except Exception:
        folders = []

    for f in folders:
        try:
            sanitized_f = str(Markup.escape(f))
            data = {"name": sanitized_f, "fullpath": os.path.join(cwd, sanitized_f)}
            data["sort"] = data["fullpath"].lower()
        except Exception:
            continue

        if os.path.isfile(os.path.join(cwd, f)):
            if folder_only:
                continue
            if file_filter != "" and file_filter != f:
                continue
            data["type"] = "file"
            data["size"] = os.path.getsize(os.path.join(cwd, f))  # pyright: ignore[reportArgumentType]

            power = 0
            while (data["size"] >> 10) > 0.3:
                power += 1
                data["size"] >>= 10  # pyright: ignore[reportArgumentType]
            units = ("", "K", "M", "G", "T")
            data["size"] = str(data["size"]) + " " + units[power] + "Byte"
        else:
            data["type"] = "dir"
            data["size"] = ""

        files.append(data)

    files = sorted(files, key=operator.itemgetter("type", "sort"))

    context = {
        "cwd": cwd,
        "files": files,
        "parentdir": parent_dir,
        "type": browse_for,
        "oldfile": old_file,
        "absolute": absolute,
    }
    return json.dumps(context)


def _config_int(to_save, x, func=int):
    return config.set_from_dictionary(to_save, x, func)


def _config_checkbox(to_save, x):
    return config.set_from_dictionary(to_save, x, lambda y: y == "on", False)


def _config_checkbox_int(to_save, x):
    return config.set_from_dictionary(to_save, x, lambda y: 1 if (y == "on") else 0, 0)


def _config_string(to_save, x):
    return config.set_from_dictionary(to_save, x, lambda y: strip_whitespaces(y) if y else y)


def extract_user_data_from_field(user, field):
    match = re.search(field + r"=(.*?)($|(?<!\\),)", user, re.IGNORECASE | re.UNICODE)
    if match:
        return match.group(1)
    else:
        raise Exception(f"Could Not Parse LDAP User: {user}")


def extract_dynamic_field_from_filter(user, filtr):
    match = re.search(r"([a-zA-Z0-9-]+)=%s", filtr, re.IGNORECASE | re.UNICODE)
    if match:
        return match.group(1)
    else:
        raise Exception("Could Not Parse LDAP Userfield: {}", user)


def extract_user_identifier(user, filtr):
    dynamic_field = extract_dynamic_field_from_filter(user, filtr)
    return extract_user_data_from_field(user, dynamic_field)
