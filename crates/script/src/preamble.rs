//! Clean-room Wallpaper Engine SceneScript JavaScript preamble and ES-module preprocessor.
//!
//! Provides standard documented SceneScript globals (`Vec2`, `Vec3`, `WEMath`, `WEColor`,
//! `WEVector`, `createScriptProperties`, `engine`, `input`, `console`) and transforms
//! per-property ES module scripts (`import`/`export`) into isolated scope factories so
//! `scriptProperties` and top-level `let`/`var` bindings never collide across properties.

/// Global SceneScript runtime preamble evaluated once per [`rquickjs::Context`].
pub(crate) const PREAMBLE_JS: &str = r#"
'use strict';

// Clean-room `Intl.DateTimeFormat` and locale-aware `Date.prototype.toLocale*String` polyfill
// for QuickJS so Wallpaper Engine clock/date SceneScripts honor `locales` and `options` (#93).
(function () {
    const LOCALES = {
        en: {
            weekdaysLong: ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'],
            weekdaysShort: ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'],
            weekdaysNarrow: ['S', 'M', 'T', 'W', 'T', 'F', 'S'],
            monthsLong: ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'],
            monthsShort: ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'],
            monthsNarrow: ['J', 'F', 'M', 'A', 'M', 'J', 'J', 'A', 'S', 'O', 'N', 'D'],
            am: 'AM', pm: 'PM', defaultHour12: true, order: 'mdy', sep: '/'
        },
        zh: {
            weekdaysLong: ['星期日', '星期一', '星期二', '星期三', '星期四', '星期五', '星期六'],
            weekdaysShort: ['周日', '周一', '周二', '周三', '周四', '周五', '周六'],
            weekdaysNarrow: ['日', '一', '二', '三', '四', '五', '六'],
            monthsLong: ['一月', '二月', '三月', '四月', '五月', '六月', '七月', '八月', '九月', '十月', '十一月', '十二月'],
            monthsShort: ['1月', '2月', '3月', '4月', '5月', '6月', '7月', '8月', '9月', '10月', '11月', '12月'],
            monthsNarrow: ['1', '2', '3', '4', '5', '6', '7', '8', '9', '10', '11', '12'],
            am: '上午', pm: '下午', defaultHour12: false, order: 'ymd', sep: '/', cjkYmd: true
        },
        ja: {
            weekdaysLong: ['日曜日', '月曜日', '火曜日', '水曜日', '木曜日', '金曜日', '土曜日'],
            weekdaysShort: ['日', '月', '火', '水', '木', '金', '土'],
            weekdaysNarrow: ['日', '月', '火', '水', '木', '金', '土'],
            monthsLong: ['1月', '2月', '3月', '4月', '5月', '6月', '7月', '8月', '9月', '10月', '11月', '12月'],
            monthsShort: ['1月', '2月', '3月', '4月', '5月', '6月', '7月', '8月', '9月', '10月', '11月', '12月'],
            monthsNarrow: ['1', '2', '3', '4', '5', '6', '7', '8', '9', '10', '11', '12'],
            am: '午前', pm: '午後', defaultHour12: false, order: 'ymd', sep: '/', cjkYmd: true
        },
        ko: {
            weekdaysLong: ['일요일', '월요일', '화요일', '수요일', '목요일', '금요일', '토요일'],
            weekdaysShort: ['일', '월', '화', '수', '목', '금', '토'],
            weekdaysNarrow: ['일', '월', '화', '수', '목', '금', '토'],
            monthsLong: ['1월', '2월', '3월', '4월', '5월', '6월', '7월', '8월', '9월', '10월', '11월', '12월'],
            monthsShort: ['1월', '2월', '3월', '4월', '5월', '6월', '7월', '8월', '9월', '10월', '11월', '12월'],
            monthsNarrow: ['1', '2', '3', '4', '5', '6', '7', '8', '9', '10', '11월', '12'],
            am: '오전', pm: '오후', defaultHour12: true, order: 'ymd', sep: '. '
        },
        tr: {
            weekdaysLong: ['Pazar', 'Pazartesi', 'Salı', 'Çarşamba', 'Perşembe', 'Cuma', 'Cumartesi'],
            weekdaysShort: ['Paz', 'Pzt', 'Sal', 'Çar', 'Per', 'Cum', 'Cmt'],
            weekdaysNarrow: ['P', 'P', 'S', 'Ç', 'P', 'C', 'C'],
            monthsLong: ['Ocak', 'Şubat', 'Mart', 'Nisan', 'Mayıs', 'Haziran', 'Temmuz', 'Ağustos', 'Eylül', 'Ekim', 'Kasım', 'Aralık'],
            monthsShort: ['Oca', 'Şub', 'Mar', 'Nis', 'May', 'Haz', 'Tem', 'Ağu', 'Eyl', 'Eki', 'Kas', 'Ara'],
            monthsNarrow: ['O', 'Ş', 'M', 'N', 'M', 'H', 'T', 'A', 'E', 'E', 'K', 'A'],
            am: 'ÖÖ', pm: 'ÖS', defaultHour12: false, order: 'dmy', sep: '.'
        },
        de: {
            weekdaysLong: ['Sonntag', 'Montag', 'Dienstag', 'Mittwoch', 'Donnerstag', 'Freitag', 'Samstag'],
            weekdaysShort: ['So.', 'Mo.', 'Di.', 'Mi.', 'Do.', 'Fr.', 'Sa.'],
            weekdaysNarrow: ['S', 'M', 'D', 'M', 'D', 'F', 'S'],
            monthsLong: ['Januar', 'Februar', 'März', 'April', 'Mai', 'Juni', 'Juli', 'August', 'September', 'Oktober', 'November', 'Dezember'],
            monthsShort: ['Jan.', 'Feb.', 'März', 'Apr.', 'Mai', 'Juni', 'Juli', 'Aug.', 'Sept.', 'Okt.', 'Nov.', 'Dez.'],
            monthsNarrow: ['J', 'F', 'M', 'A', 'M', 'J', 'J', 'A', 'S', 'O', 'N', 'D'],
            am: 'AM', pm: 'PM', defaultHour12: false, order: 'dmy', sep: '.'
        },
        fr: {
            weekdaysLong: ['dimanche', 'lundi', 'mardi', 'mercredi', 'jeudi', 'vendredi', 'samedi'],
            weekdaysShort: ['dim.', 'lun.', 'mar.', 'mer.', 'jeu.', 'ven.', 'sam.'],
            weekdaysNarrow: ['D', 'L', 'M', 'M', 'J', 'V', 'S'],
            monthsLong: ['janvier', 'février', 'mars', 'avril', 'mai', 'juin', 'juillet', 'août', 'septembre', 'octobre', 'novembre', 'décembre'],
            monthsShort: ['janv.', 'févr.', 'mars', 'avr.', 'mai', 'juin', 'juil.', 'août', 'sept.', 'oct.', 'nov.', 'déc.'],
            monthsNarrow: ['J', 'F', 'M', 'A', 'M', 'J', 'J', 'A', 'S', 'O', 'N', 'D'],
            am: 'AM', pm: 'PM', defaultHour12: false, order: 'dmy', sep: '/'
        },
        es: {
            weekdaysLong: ['domingo', 'lunes', 'martes', 'miércoles', 'jueves', 'viernes', 'sábado'],
            weekdaysShort: ['dom', 'lun', 'mar', 'mié', 'jue', 'vie', 'sáb'],
            weekdaysNarrow: ['D', 'L', 'M', 'X', 'J', 'V', 'S'],
            monthsLong: ['enero', 'febrero', 'marzo', 'abril', 'mayo', 'junio', 'julio', 'agosto', 'septiembre', 'octubre', 'noviembre', 'diciembre'],
            monthsShort: ['ene', 'feb', 'mar', 'abr', 'may', 'jun', 'jul', 'ago', 'sep', 'oct', 'nov', 'dic'],
            monthsNarrow: ['E', 'F', 'M', 'A', 'M', 'J', 'J', 'A', 'S', 'O', 'N', 'D'],
            am: 'a. m.', pm: 'p. m.', defaultHour12: false, order: 'dmy', sep: '/'
        },
        ru: {
            weekdaysLong: ['воскресенье', 'понедельник', 'вторник', 'среда', 'четверг', 'пятница', 'суббота'],
            weekdaysShort: ['вс', 'пн', 'вт', 'ср', 'чт', 'пт', 'сб'],
            weekdaysNarrow: ['В', 'П', 'В', 'С', 'Ч', 'П', 'С'],
            monthsLong: ['январь', 'февраль', 'март', 'апрель', 'май', 'июнь', 'июль', 'август', 'сентябрь', 'октябрь', 'ноябрь', 'декабрь'],
            monthsShort: ['янв.', 'февр.', 'март', 'апр.', 'май', 'июнь', 'июль', 'авг.', 'сент.', 'окт.', 'нояб.', 'дек.'],
            monthsNarrow: ['Я', 'Ф', 'М', 'А', 'М', 'И', 'И', 'А', 'С', 'О', 'Н', 'Д'],
            am: 'AM', pm: 'PM', defaultHour12: false, order: 'dmy', sep: '.'
        }
    };

    function pad2(n) { return n < 10 ? '0' + n : String(n); }

    function resolveLocale(locales) {
        let tag = '';
        if (Array.isArray(locales) && locales.length > 0) {
            tag = String(locales[0] || '');
        } else if (typeof locales === 'string') {
            tag = locales;
        }
        const raw = tag.trim().toLowerCase().replace(/_/g, '-');
        const lang = raw.split('-')[0];
        if (lang && LOCALES[lang]) {
            const base = LOCALES[lang];
            if (lang === 'en' && (raw === 'en-gb' || raw === 'en-au' || raw === 'en-nz')) {
                return Object.assign({}, base, { order: 'dmy', defaultHour12: false });
            }
            return base;
        }
        return LOCALES.en;
    }

    function expandStyles(opts, mode) {
        const o = opts && typeof opts === 'object' ? Object.assign({}, opts) : {};
        if (o.dateStyle) {
            if (o.dateStyle === 'full') {
                o.weekday = 'long'; o.year = 'numeric'; o.month = 'long'; o.day = 'numeric';
            } else if (o.dateStyle === 'long') {
                o.year = 'numeric'; o.month = 'long'; o.day = 'numeric';
            } else if (o.dateStyle === 'medium') {
                o.year = 'numeric'; o.month = 'short'; o.day = 'numeric';
            } else {
                o.year = 'numeric'; o.month = 'numeric'; o.day = 'numeric';
            }
        }
        if (o.timeStyle) {
            o.hour = '2-digit'; o.minute = '2-digit';
            if (o.timeStyle !== 'short') o.second = '2-digit';
        }
        const hasAnyDate = !!(o.weekday || o.year || o.month || o.day);
        const hasAnyTime = !!(o.hour || o.minute || o.second);
        if (!hasAnyDate && !hasAnyTime) {
            if (mode === 'date') {
                o.year = 'numeric'; o.month = 'numeric'; o.day = 'numeric';
            } else if (mode === 'time') {
                o.hour = '2-digit'; o.minute = '2-digit'; o.second = '2-digit';
            } else {
                o.year = 'numeric'; o.month = 'numeric'; o.day = 'numeric';
                o.hour = '2-digit'; o.minute = '2-digit'; o.second = '2-digit';
            }
        }
        return o;
    }

    function formatDateParts(dateObj, locales, options, mode) {
        const d = dateObj instanceof Date ? dateObj : new Date(dateObj === undefined ? Date.now() : dateObj);
        if (Number.isNaN(d.getTime())) return [{ type: 'literal', value: 'Invalid Date' }];
        const loc = resolveLocale(locales);
        const o = expandStyles(options, mode);
        const parts = [];

        const yearVal = d.getFullYear();
        const monthIdx = d.getMonth();
        const dayVal = d.getDate();
        const wdIdx = d.getDay();

        const hasDate = !!(o.weekday || o.year || o.month || o.day);
        const hasTime = !!(o.hour || o.minute || o.second);

        if (hasDate) {
            const wdStr = o.weekday === 'long' ? loc.weekdaysLong[wdIdx]
                : o.weekday === 'short' ? loc.weekdaysShort[wdIdx]
                : o.weekday === 'narrow' ? loc.weekdaysNarrow[wdIdx]
                : null;
            const yStr = o.year === '2-digit' ? pad2(yearVal % 100)
                : o.year ? String(yearVal) : null;
            const mStr = o.month === 'long' ? loc.monthsLong[monthIdx]
                : o.month === 'short' ? loc.monthsShort[monthIdx]
                : o.month === 'narrow' ? loc.monthsNarrow[monthIdx]
                : o.month === '2-digit' ? pad2(monthIdx + 1)
                : o.month === 'numeric' ? String(monthIdx + 1)
                : null;
            const dStr = o.day === '2-digit' ? pad2(dayVal)
                : o.day === 'numeric' ? String(dayVal)
                : null;
            const monthIsWord = o.month === 'long' || o.month === 'short' || o.month === 'narrow';

            if (wdStr && !loc.cjkYmd) {
                parts.push({ type: 'weekday', value: wdStr });
                if (yStr || mStr || dStr) parts.push({ type: 'literal', value: ', ' });
            }

            if (loc.cjkYmd && (yStr || mStr || dStr)) {
                if (monthIsWord) {
                    if (yStr) { parts.push({ type: 'year', value: yStr }); parts.push({ type: 'literal', value: '年' }); }
                    if (mStr) { parts.push({ type: 'month', value: mStr }); }
                    if (dStr) { parts.push({ type: 'day', value: dStr }); parts.push({ type: 'literal', value: '日' }); }
                } else {
                    const seq = [
                        yStr ? { type: 'year', value: yStr } : null,
                        mStr ? { type: 'month', value: mStr } : null,
                        dStr ? { type: 'day', value: dStr } : null
                    ].filter(Boolean);
                    seq.forEach((p, i) => {
                        if (i > 0) parts.push({ type: 'literal', value: loc.sep });
                        parts.push(p);
                    });
                }
                if (wdStr) {
                    parts.push({ type: 'literal', value: ' ' });
                    parts.push({ type: 'weekday', value: wdStr });
                }
            } else if (yStr || mStr || dStr) {
                if (monthIsWord) {
                    if (loc.order === 'dmy') {
                        if (dStr) { parts.push({ type: 'day', value: dStr }); if (mStr || yStr) parts.push({ type: 'literal', value: ' ' }); }
                        if (mStr) { parts.push({ type: 'month', value: mStr }); if (yStr) parts.push({ type: 'literal', value: ' ' }); }
                        if (yStr) parts.push({ type: 'year', value: yStr });
                    } else {
                        if (mStr) { parts.push({ type: 'month', value: mStr }); if (dStr) parts.push({ type: 'literal', value: ' ' }); }
                        if (dStr) { parts.push({ type: 'day', value: dStr }); if (yStr) parts.push({ type: 'literal', value: ', ' }); }
                        else if (mStr && yStr) parts.push({ type: 'literal', value: ' ' });
                        if (yStr) parts.push({ type: 'year', value: yStr });
                    }
                } else {
                    const orderMap = { y: yStr ? { type: 'year', value: yStr } : null, m: mStr ? { type: 'month', value: mStr } : null, d: dStr ? { type: 'day', value: dStr } : null };
                    const seq = loc.order.split('').map(k => orderMap[k]).filter(Boolean);
                    seq.forEach((p, i) => {
                        if (i > 0) parts.push({ type: 'literal', value: loc.sep });
                        parts.push(p);
                    });
                }
            } else if (wdStr && loc.cjkYmd) {
                parts.push({ type: 'weekday', value: wdStr });
            }
        }

        if (hasDate && hasTime) {
            parts.push({ type: 'literal', value: ', ' });
        }

        if (hasTime) {
            const h24 = d.getHours();
            const min = d.getMinutes();
            const sec = d.getSeconds();
            const use12 = o.hourCycle
                ? (o.hourCycle === 'h11' || o.hourCycle === 'h12')
                : (typeof o.hour12 === 'boolean' ? o.hour12 : loc.defaultHour12);
            const isPm = h24 >= 12;
            const hDisp = use12 ? ((h24 % 12) || 12) : h24;
            const timeSeq = [];
            if (o.hour) {
                timeSeq.push({ type: 'hour', value: o.hour === '2-digit' ? pad2(hDisp) : String(hDisp) });
            }
            if (o.minute) {
                timeSeq.push({ type: 'minute', value: o.minute === '2-digit' || o.hour ? pad2(min) : String(min) });
            }
            if (o.second) {
                timeSeq.push({ type: 'second', value: o.second === '2-digit' || o.minute ? pad2(sec) : String(sec) });
            }
            timeSeq.forEach((p, i) => {
                if (i > 0) parts.push({ type: 'literal', value: ':' });
                parts.push(p);
            });
            if (use12 && o.hour) {
                parts.push({ type: 'literal', value: ' ' });
                parts.push({ type: 'dayPeriod', value: isPm ? loc.pm : loc.am });
            }
        }

        return parts;
    }

    function formatDate(dateObj, locales, options, mode) {
        return formatDateParts(dateObj, locales, options, mode).map(p => p.value).join('');
    }

    Date.prototype.toLocaleDateString = function (locales, options) {
        return formatDate(this, locales, options, 'date');
    };
    Date.prototype.toLocaleTimeString = function (locales, options) {
        return formatDate(this, locales, options, 'time');
    };
    Date.prototype.toLocaleString = function (locales, options) {
        return formatDate(this, locales, options, 'datetime');
    };

    if (typeof globalThis.Intl !== 'object' || globalThis.Intl === null) {
        globalThis.Intl = {};
    }
    if (typeof globalThis.Intl.DateTimeFormat !== 'function') {
        globalThis.Intl.DateTimeFormat = function DateTimeFormat(locales, options) {
            const loc = locales;
            const opts = options;
            return {
                format(date) { return formatDate(date, loc, opts, 'date'); },
                formatToParts(date) { return formatDateParts(date, loc, opts, 'date'); },
                resolvedOptions() { return Object.assign({ locale: typeof loc === 'string' && loc ? loc : 'en-US' }, opts || {}); }
            };
        };
    }
})();

class Vec2 {
    constructor(x, y) {
        if (typeof x === 'string') {
            const p = x.trim().split(/\s+/);
            this.x = Number(p[0]) || 0;
            this.y = p.length > 1 ? (Number(p[1]) || 0) : this.x;
        } else if (x && typeof x === 'object') {
            this.x = Number(x.x) || 0;
            this.y = Number(x.y) || 0;
        } else if (x === undefined) {
            this.x = 0;
            this.y = 0;
        } else if (y === undefined) {
            this.x = Number(x) || 0;
            this.y = this.x;
        } else {
            this.x = Number(x) || 0;
            this.y = Number(y) || 0;
        }
    }
    copy() { return new Vec2(this.x, this.y); }
    add(v) {
        if (typeof v === 'number') return new Vec2(this.x + v, this.y + v);
        return new Vec2(this.x + (v.x || 0), this.y + (v.y || 0));
    }
    subtract(v) {
        if (typeof v === 'number') return new Vec2(this.x - v, this.y - v);
        return new Vec2(this.x - (v.x || 0), this.y - (v.y || 0));
    }
    multiply(v) {
        if (typeof v === 'number') return new Vec2(this.x * v, this.y * v);
        return new Vec2(this.x * (v.x || 0), this.y * (v.y || 0));
    }
    divide(v) {
        if (typeof v === 'number') return new Vec2(this.x / v, this.y / v);
        return new Vec2(this.x / (v.x || 1), this.y / (v.y || 1));
    }
    length() { return Math.hypot(this.x, this.y); }
    lengthSqr() { return this.x * this.x + this.y * this.y; }
    normalize() {
        const l = this.length();
        return l > 1e-8 ? new Vec2(this.x / l, this.y / l) : new Vec2(0, 0);
    }
    dot(v) { return this.x * v.x + this.y * v.y; }
    min(v) {
        if (typeof v === 'number') return new Vec2(Math.min(this.x, v), Math.min(this.y, v));
        return new Vec2(Math.min(this.x, v.x), Math.min(this.y, v.y));
    }
    max(v) {
        if (typeof v === 'number') return new Vec2(Math.max(this.x, v), Math.max(this.y, v));
        return new Vec2(Math.max(this.x, v.x), Math.max(this.y, v.y));
    }
    abs() { return new Vec2(Math.abs(this.x), Math.abs(this.y)); }
    round() { return new Vec2(Math.round(this.x), Math.round(this.y)); }
    floor() { return new Vec2(Math.floor(this.x), Math.floor(this.y)); }
    ceil() { return new Vec2(Math.ceil(this.x), Math.ceil(this.y)); }
    mix(v, t) { return new Vec2(this.x + (v.x - this.x) * t, this.y + (v.y - this.y) * t); }
    equals(v) { return !!v && this.x === v.x && this.y === v.y; }
    toString() { return this.x + ' ' + this.y; }
}

class Vec3 {
    constructor(x, y, z) {
        if (typeof x === 'string') {
            const p = x.trim().split(/\s+/);
            this.x = Number(p[0]) || 0;
            this.y = p.length > 1 ? (Number(p[1]) || 0) : this.x;
            this.z = p.length > 2 ? (Number(p[2]) || 0) : this.y;
        } else if (x && typeof x === 'object') {
            this.x = Number(x.x) || 0;
            this.y = Number(x.y) || 0;
            this.z = Number(x.z) || 0;
        } else if (x === undefined) {
            this.x = 0;
            this.y = 0;
            this.z = 0;
        } else if (y === undefined) {
            this.x = Number(x) || 0;
            this.y = this.x;
            this.z = this.x;
        } else {
            this.x = Number(x) || 0;
            this.y = Number(y) || 0;
            this.z = z === undefined ? 0 : (Number(z) || 0);
        }
    }
    get r() { return this.x; }
    set r(v) { this.x = Number(v) || 0; }
    get g() { return this.y; }
    set g(v) { this.y = Number(v) || 0; }
    get b() { return this.z; }
    set b(v) { this.z = Number(v) || 0; }
    copy() { return new Vec3(this.x, this.y, this.z); }
    add(v) {
        if (typeof v === 'number') return new Vec3(this.x + v, this.y + v, this.z + v);
        return new Vec3(this.x + (v.x || 0), this.y + (v.y || 0), this.z + (v.z || 0));
    }
    subtract(v) {
        if (typeof v === 'number') return new Vec3(this.x - v, this.y - v, this.z - v);
        return new Vec3(this.x - (v.x || 0), this.y - (v.y || 0), this.z - (v.z || 0));
    }
    multiply(v) {
        if (typeof v === 'number') return new Vec3(this.x * v, this.y * v, this.z * v);
        return new Vec3(this.x * (v.x || 0), this.y * (v.y || 0), this.z * (v.z || 0));
    }
    divide(v) {
        if (typeof v === 'number') return new Vec3(this.x / v, this.y / v, this.z / v);
        return new Vec3(this.x / (v.x || 1), this.y / (v.y || 1), this.z / (v.z || 1));
    }
    length() { return Math.hypot(this.x, this.y, this.z); }
    lengthSqr() { return this.x * this.x + this.y * this.y + this.z * this.z; }
    normalize() {
        const l = this.length();
        return l > 1e-8 ? new Vec3(this.x / l, this.y / l, this.z / l) : new Vec3(0, 0, 0);
    }
    dot(v) { return this.x * v.x + this.y * v.y + this.z * v.z; }
    cross(v) {
        return new Vec3(
            this.y * v.z - this.z * v.y,
            this.z * v.x - this.x * v.z,
            this.x * v.y - this.y * v.x
        );
    }
    min(v) {
        if (typeof v === 'number') return new Vec3(Math.min(this.x, v), Math.min(this.y, v), Math.min(this.z, v));
        return new Vec3(Math.min(this.x, v.x), Math.min(this.y, v.y), Math.min(this.z, v.z));
    }
    max(v) {
        if (typeof v === 'number') return new Vec3(Math.max(this.x, v), Math.max(this.y, v), Math.max(this.z, v));
        return new Vec3(Math.max(this.x, v.x), Math.max(this.y, v.y), Math.max(this.z, v.z));
    }
    abs() { return new Vec3(Math.abs(this.x), Math.abs(this.y), Math.abs(this.z)); }
    round() { return new Vec3(Math.round(this.x), Math.round(this.y), Math.round(this.z)); }
    floor() { return new Vec3(Math.floor(this.x), Math.floor(this.y), Math.floor(this.z)); }
    ceil() { return new Vec3(Math.ceil(this.x), Math.ceil(this.y), Math.ceil(this.z)); }
    mix(v, t) {
        return new Vec3(
            this.x + (v.x - this.x) * t,
            this.y + (v.y - this.y) * t,
            this.z + (v.z - this.z) * t
        );
    }
    equals(v) { return !!v && this.x === v.x && this.y === v.y && this.z === v.z; }
    toString() { return this.x + ' ' + this.y + ' ' + this.z; }
}

globalThis.Vec2 = Vec2;
globalThis.Vec3 = Vec3;
globalThis.__weMakeVec2 = (x, y) => new Vec2(x, y);
globalThis.__weMakeVec3 = (x, y, z) => new Vec3(x, y, z);

globalThis.__WE_MODULES = {
    WEMath: {
        deg2rad: Math.PI / 180.0,
        rad2deg: 180.0 / Math.PI,
        mix(a, b, t) { return a + (b - a) * t; },
        clamp(v, lo, hi) { return Math.min(Math.max(v, lo), hi); },
        smoothStep(edge0, edge1, x) {
            const d = edge1 - edge0;
            const t = d !== 0 ? Math.min(Math.max((x - edge0) / d, 0.0), 1.0) : 0.0;
            return t * t * (3.0 - 2.0 * t);
        },
        sign(x) { return x > 0 ? 1 : (x < 0 ? -1 : 0); },
        fract(x) { return x - Math.floor(x); },
        mod(x, y) { return y !== 0 ? ((x % y) + y) % y : 0; },
        step(edge, x) { return x < edge ? 0.0 : 1.0; },
    },
    WEColor: {
        normalizeColor(v) {
            if (typeof v === 'string') return new Vec3(v);
            if (v instanceof Vec3) return v.copy();
            return new Vec3(1, 1, 1);
        },
        rgb2hsv(c) {
            const r = c.x, g = c.y, b = c.z;
            const max = Math.max(r, g, b), min = Math.min(r, g, b);
            const d = max - min;
            let h = 0;
            const s = max === 0 ? 0 : d / max;
            const v = max;
            if (d !== 0) {
                if (max === r) h = ((g - b) / d + (g < b ? 6 : 0)) / 6;
                else if (max === g) h = ((b - r) / d + 2) / 6;
                else h = ((r - g) / d + 4) / 6;
            }
            return new Vec3(h, s, v);
        },
        hsv2rgb(c) {
            const h = c.x, s = c.y, v = c.z;
            const i = Math.floor(h * 6);
            const f = h * 6 - i;
            const p = v * (1 - s);
            const q = v * (1 - f * s);
            const t = v * (1 - (1 - f) * s);
            switch (i % 6) {
                case 0: return new Vec3(v, t, p);
                case 1: return new Vec3(q, v, p);
                case 2: return new Vec3(p, v, t);
                case 3: return new Vec3(p, q, v);
                case 4: return new Vec3(t, p, v);
                default: return new Vec3(v, p, q);
            }
        },
    },
    WEVector: {
        angleVector2(deg) {
            const r = deg * (Math.PI / 180.0);
            return new Vec2(Math.cos(r), Math.sin(r));
        },
        vectorAngle2(v) {
            return Math.atan2(v.y, v.x) * (180.0 / Math.PI);
        },
        angleVector3(angles) {
            const pitch = ((angles && angles.x) || 0) * (Math.PI / 180.0);
            const yaw = ((angles && angles.y) || 0) * (Math.PI / 180.0);
            const cp = Math.cos(pitch);
            return new Vec3(cp * Math.cos(yaw), Math.sin(pitch), cp * Math.sin(yaw));
        },
        vectorAngle3(v) {
            const vx = (v && v.x) || 0;
            const vy = (v && v.y) || 0;
            const vz = (v && v.z) || 0;
            const horiz = Math.hypot(vx, vz);
            const pitch = Math.atan2(vy, horiz) * (180.0 / Math.PI);
            const yaw = Math.atan2(vz, vx) * (180.0 / Math.PI);
            return new Vec3(pitch, yaw, 0);
        },
    },
};

globalThis.shared = {};

globalThis.__createScriptPropertiesWithOverrides = function(overrides) {
    const props = {};
    const addField = function(cfg) {
        if (cfg && typeof cfg.name === 'string') {
            let val = cfg.value;
            if (overrides && Object.prototype.hasOwnProperty.call(overrides, cfg.name)) {
                val = overrides[cfg.name];
            }
            props[cfg.name] = val;
        }
        return builder;
    };
    const addColorField = function(cfg) {
        if (cfg && typeof cfg.name === 'string') {
            let val = cfg.value;
            if (overrides && Object.prototype.hasOwnProperty.call(overrides, cfg.name)) {
                val = overrides[cfg.name];
            }
            props[cfg.name] = typeof val === 'string' ? new Vec3(val) : val;
        }
        return builder;
    };
    const builder = {
        addSlider: addField,
        addCheckbox: addField,
        addText: addField,
        addCombo: addField,
        addColor: addColorField,
        addFile: addField,
        addDirectory: addField,
        addTextBox: addField,
        finish() { return props; },
    };
    return builder;
};

globalThis.createScriptProperties = function() {
    return globalThis.__createScriptPropertiesWithOverrides(null);
};

globalThis.__weTimers = [];
globalThis.__weNextTimerId = 1;
globalThis.__weAudioBuffers = [];
globalThis.__weScripts = [];
globalThis.__weLayers = {};
globalThis.__weLayerList = [];
globalThis.__weLayerOrder = [];
globalThis.__weMutatedLayers = Object.create(null);
globalThis.__weLayerOps = [];
globalThis.__weSoundCommands = [];
globalThis.__weAnimations = [];
globalThis.__weShortcutRequests = [];
globalThis.__weShortcutAllowed = false;
globalThis.__weShortcutUsed = false;
globalThis.__weNextDynId = 1;

globalThis.localStorage = (function() {
    const store = Object.create(null);
    return {
        LOCATION_GLOBAL: 0,
        LOCATION_SCREEN: 1,
        get(key) { return Object.prototype.hasOwnProperty.call(store, key) ? store[key] : undefined; },
        set(key, val) { store[key] = val; },
        delete(key) { delete store[key]; },
        clear() { for (const k in store) delete store[k]; },
    };
})();

globalThis.MediaPlaybackEvent = {
    PLAYBACK_STOPPED: 0,
    PLAYBACK_PLAYING: 1,
    PLAYBACK_PAUSED: 2,
};

globalThis.__weScene = {
    ambientColor: new Vec3(1, 1, 1),
    skylightColor: new Vec3(1, 1, 1),
    clearColor: new Vec3(0, 0, 0),
    bloomStrength: 2.0,
    bloomThreshold: 0.65,
    fov: 50.0,
    camerashake: false,
    getLayer(name) {
        if (typeof name === 'number') {
            return globalThis.__weLayerList[name] || null;
        }
        if (typeof name !== 'string') return null;
        return globalThis.__weLayers[name] || null;
    },
    getInitialLayer(name) {
        return this.getLayer(name);
    },
    getLayerCount() {
        return globalThis.__weLayerList.length;
    },
    getLayerIndex(layer) {
        // A layer object is looked up by its key: several layers can share a name.
        const name = typeof layer === 'string' ? layer : (layer && (layer.__key || layer.name));
        const index = globalThis.__weLayerOrder.indexOf(name);
        if (index >= 0) return index;
        for (let i = 0; i < globalThis.__weLayerList.length; i++) {
            if (globalThis.__weLayerList[i].name === name) return i;
        }
        return 0;
    },
    enumerateLayers() {
        return globalThis.__weLayerList.slice();
    },
    getCameraTransforms() {
        return {
            eye: new Vec3(0, 0, 1),
            center: new Vec3(0, 0, 0),
            up: new Vec3(0, 1, 0),
        };
    },
    getInitialCameraTransforms() {
        return this.getCameraTransforms();
    },
    createLayer(asset) {
        const name = '__dyn_' + (globalThis.__weNextDynId++);
        const layer = globalThis.__weRegisterLayer({
            name: name,
            origin: [0, 0, 0],
            scale: [1, 1, 1],
            angles: [0, 0, 0],
            alpha: 1,
            visible: true,
            color: [1, 1, 1],
            text: '',
        });
        globalThis.__weLayerOps.push({ op: 'create', name: name, asset: String(asset || '') });
        return layer;
    },
    destroyLayer(layer) {
        if (!layer || typeof layer.__key !== 'string') return;
        const name = layer.__key;
        globalThis.__weLayerOps.push({ op: 'destroy', name: name });
        delete globalThis.__weLayers[name];
        delete globalThis.__weMutatedLayers[name];
        const idx = globalThis.__weLayerList.indexOf(layer);
        if (idx >= 0) globalThis.__weLayerList.splice(idx, 1);
    },
    sortLayer(layer, index) {
        if (!layer || typeof layer.__key !== 'string') return;
        const idx = Math.max(0, Math.floor(Number(index) || 0));
        globalThis.__weLayerOps.push({ op: 'sort', name: layer.__key, index: idx });
    },
};

globalThis.__weRegisterLayer = function(d) {
    const existing = globalThis.__weLayers[d.name];
    if (existing) {
        return existing;
    }
    const name = d.name;
    const markDirty = () => { globalThis.__weMutatedLayers[name] = true; };
    const layer = {
        // Layers that share a name have a number after it, which scripts do not see.
        name: name.split('\u0001')[0],
        __key: name,
        __origin: new Vec3(d.origin[0], d.origin[1], d.origin[2]),
        __scale: new Vec3(d.scale[0], d.scale[1], d.scale[2]),
        __angles: new Vec3(d.angles[0], d.angles[1], d.angles[2]),
        __alpha: d.alpha,
        __visible: d.visible,
        __color: new Vec3(d.color[0], d.color[1], d.color[2]),
        __text: d.text,
        __alignment: d.alignment || 'center',
        __texFrame: null,
        __texFrameCount: 1,
        __texDuration: 1.0,
        __texPlaying: true,
        __texControlled: false,
        __texElapsed: 0.0,
        get origin() { return this.__origin.copy(); },
        set origin(v) { this.__origin = new Vec3(v); markDirty(); },
        get scale() { return this.__scale.copy(); },
        set scale(v) { this.__scale = new Vec3(v); markDirty(); },
        get angles() { return this.__angles.copy(); },
        set angles(v) { this.__angles = new Vec3(v); markDirty(); },
        get alpha() { return this.__alpha; },
        set alpha(v) { this.__alpha = Number(v) || 0; markDirty(); },
        get visible() { return this.__visible; },
        set visible(v) {
            const shown = Boolean(v);
            // A hidden sound layer cannot be heard.
            if (this.__sound && shown !== this.__visible) {
                if (!shown) this.stop();
                else if (!this.__sound.startSilent) this.play();
            }
            this.__visible = shown;
            markDirty();
        },
        get color() { return this.__color.copy(); },
        set color(v) { this.__color = new Vec3(v); markDirty(); },
        get text() { return this.__text; },
        set text(v) { this.__text = String(v == null ? '' : v); markDirty(); },
        get alignment() { return this.__alignment; },
        set alignment(v) { this.__alignment = String(v || 'center'); markDirty(); },
        // `{ single, startSilent, playing, volume }` for sound layers.
        __sound: null,
        __animations: [],
        play() { this.__soundCommand('play', true); },
        stop() { this.__soundCommand('stop', false); },
        pause() { this.__soundCommand('pause', false); },
        isPlaying() { return !!this.__sound && this.__sound.playing; },
        get volume() { return this.__sound ? this.__sound.volume : 1.0; },
        set volume(v) {
            const volume = Math.min(1, Math.max(0, Number(v) || 0));
            if (!this.__sound || this.__sound.volume === volume) return;
            this.__sound.volume = volume;
            globalThis.__weSoundCommands.push({ layer: name, action: 'volume', value: volume });
        },
        __soundCommand(action, playing) {
            if (!this.__sound) return;
            // Only the player knows when a sound that plays once is over.
            if (!playing || !this.__sound.single) this.__sound.playing = playing;
            globalThis.__weSoundCommands.push({ layer: name, action: action });
        },
        getMaterial() { return {}; },
        getEffect(nameOrIdx) {
            return {
                name: String(nameOrIdx == null ? '' : nameOrIdx),
                visible: true,
                getMaterial() { return {}; },
            };
        },
        getEffectCount() { return 0; },
        getAnimation(animName) {
            const wanted = String(animName == null ? '' : animName);
            const known = this.__animations;
            const found = known.find((a) => a.name === wanted) || (wanted === '' ? known[0] : null);
            if (found) return found;
            return {
                name: wanted,
                rate: 1.0,
                blend: 1.0,
                play() {},
                pause() {},
                stop() {},
                isPlaying() { return true; },
                getFrame() { return 0; },
                setFrame() {},
            };
        },
        getAnimationLayer(nameOrIdx) { return this.getAnimation(nameOrIdx); },
        getAnimationLayerCount() { return 0; },
        getParticle(pName) {
            return {
                name: String(pName == null ? '' : pName),
                start() {},
                stop() {},
                pause() {},
                isPlaying() { return true; },
                getControlPoint() { return { offset: new Vec3(0, 0, 0) }; },
            };
        },
        getVideoTexture() {
            return {
                play() {},
                pause() {},
                stop() {},
                isPlaying() { return true; },
                getCurrentTime() { return 0; },
                setCurrentTime() {},
                getDuration() { return 0; },
            };
        },
        getParent() { return null; },
        getChildren() { return []; },
        size: new Vec2(100, 100),
        parallaxDepth: new Vec2(0, 0),
        solid: false,
        id: 0,
        getTextureAnimation() {
            const self = this;
            return {
                setFrame(idx) {
                    const raw = Math.max(0, Math.floor(Number(idx) || 0));
                    const fc = self.__texFrameCount | 0;
                    const n = fc > 1 ? Math.min(fc - 1, raw) : raw;
                    self.__texControlled = true;
                    if (self.__texDuration > 0 && fc > 1) {
                        self.__texElapsed = (n / fc) * self.__texDuration;
                    }
                    if (self.__texFrame !== n) {
                        self.__texFrame = n;
                        markDirty();
                    }
                },
                getFrame() {
                    if (self.__texFrame != null) return self.__texFrame;
                    const fc = Math.max(1, self.__texFrameCount | 0);
                    const dur = self.__texDuration > 0 ? self.__texDuration : 1.0;
                    const phase = ((self.__texElapsed % dur) + dur) % dur;
                    return Math.min(fc - 1, Math.floor((phase / dur) * fc));
                },
                play() {
                    self.__texControlled = true;
                    self.__texPlaying = true;
                    if (self.__texFrame == null) {
                        self.__texFrame = 0;
                    }
                    markDirty();
                },
                pause() {
                    self.__texControlled = true;
                    self.__texPlaying = false;
                    if (self.__texFrame == null) {
                        self.__texFrame = this.getFrame();
                    }
                    markDirty();
                },
                stop() {
                    self.__texControlled = true;
                    self.__texPlaying = false;
                    self.__texElapsed = 0.0;
                    if (self.__texFrame !== 0) {
                        self.__texFrame = 0;
                    }
                    markDirty();
                },
                isPlaying() { return !!self.__texPlaying; },
                get frameCount() { return Math.max(1, self.__texFrameCount | 0); },
                get duration() { return self.__texDuration > 0 ? self.__texDuration : 1.0; },
            };
        },
        getLayer(n) { return globalThis.__weScene.getLayer(n); },
    };
    globalThis.__weLayers[name] = layer;
    globalThis.__weLayerList.push(layer);
    return layer;
};

// Controls for a timeline animation. The renderer computes the frame from the scene time, so it only
// needs to know when a script changes something.
globalThis.__weRegisterAnimation = function(layerName, d) {
    const layer = globalThis.__weLayers[layerName];
    if (!layer || layer.__animations.some((a) => a.__key === d.key)) return;
    let frame = 0;
    let rate = 1.0;
    let playing = !!d.playing;
    const animation = {
        name: d.name,
        blend: 1.0,
        __key: d.key,
        __changed: false,
        get fps() { return d.fps; },
        get frameCount() { return d.length; },
        get duration() { return d.fps > 0 ? d.length / d.fps : 0; },
        get rate() { return rate; },
        set rate(v) { rate = Number(v) || 0; this.__changed = true; },
        play() {
            if (playing) return;
            // One that plays once starts over after it ends.
            if (d.mode === 'single' && frame >= d.length) frame = 0;
            playing = true;
            this.__changed = true;
        },
        pause() {
            if (!playing) return;
            playing = false;
            this.__changed = true;
        },
        stop() {
            frame = 0;
            playing = false;
            this.__changed = true;
        },
        isPlaying() { return playing; },
        getFrame() {
            if (d.mode !== 'mirror' || d.length <= 0) return frame;
            return frame <= d.length ? frame : 2 * d.length - frame;
        },
        setFrame(v) {
            frame = Math.min(d.length, Math.max(0, Number(v) || 0));
            this.__changed = true;
        },
        __tick(frametime) {
            if (!playing) return;
            frame += frametime * d.fps * rate;
            if (d.mode === 'single') {
                frame = Math.max(0, frame);
                if (frame >= d.length) {
                    frame = d.length;
                    playing = false;
                }
                return;
            }
            const period = d.mode === 'mirror' ? 2 * d.length : d.length;
            if (period > 0) frame = ((frame % period) + period) % period;
        },
        __state() { return { key: d.key, frame: frame, rate: rate, playing: playing }; },
    };
    layer.__animations.push(animation);
    globalThis.__weAnimations.push(animation);
};

// What a script sees as `thisObject`: its layer, but `getAnimation()` without a name is the animation
// of the property the script is on.
globalThis.__weThisObject = function(layer, key) {
    const own = layer.__animations.find((a) => a.__key === key);
    if (!own) return layer;
    return new Proxy(layer, {
        get(target, prop) {
            if (prop === 'getAnimation') {
                return (name) => (name == null || name === '' ? own : target.getAnimation(name));
            }
            return Reflect.get(target, prop, target);
        },
        set(target, prop, value) { return Reflect.set(target, prop, value, target); },
    });
};

globalThis.__weRegisterSound = function(layerName, d) {
    const layer = globalThis.__weLayers[layerName];
    if (!layer) return;
    d.playing = d.playing && layer.__visible;
    layer.__sound = d;
};

globalThis.__weSetPlayingSounds = function(names) {
    const layers = globalThis.__weLayerList;
    for (let i = 0; i < layers.length; i++) {
        if (layers[i].__sound) layers[i].__sound.playing = names.includes(layers[i].__key);
    }
};

globalThis.__weSetLayerTexAnim = function(name, frameCount, duration) {
    const l = globalThis.__weLayers[name];
    if (!l) return;
    l.__texFrameCount = Math.max(1, Math.floor(Number(frameCount) || 1));
    l.__texDuration = Math.max(1.0 / 120.0, Number(duration) || 1.0);
};

globalThis.__weTakeLayerMutations = function() {
    const keys = Object.keys(globalThis.__weMutatedLayers);
    if (keys.length === 0) return null;
    const out = [];
    for (let i = 0; i < keys.length; i++) {
        const k = keys[i];
        const l = globalThis.__weLayers[k];
        if (!l) continue;
        out.push({
            name: l.__key,
            origin: [l.__origin.x, l.__origin.y, l.__origin.z],
            scale: [l.__scale.x, l.__scale.y, l.__scale.z],
            angles: [l.__angles.x, l.__angles.y, l.__angles.z],
            alpha: l.__alpha,
            visible: l.__visible,
            color: [l.__color.x, l.__color.y, l.__color.z],
            text: l.__text,
            texFrame: l.__texFrame,
            alignment: l.__alignment,
        });
    }
    globalThis.__weMutatedLayers = Object.create(null);
    return JSON.stringify(out);
};

globalThis.__weTakeSceneOps = function() {
    // A handler stopped by the time limit never gets to clear this.
    globalThis.__weShortcutAllowed = false;
    const animations = [];
    for (let i = 0; i < globalThis.__weAnimations.length; i++) {
        const animation = globalThis.__weAnimations[i];
        if (!animation.__changed) continue;
        animation.__changed = false;
        animations.push(animation.__state());
    }
    if (
        animations.length === 0 &&
        globalThis.__weLayerOps.length === 0 &&
        globalThis.__weSoundCommands.length === 0 &&
        globalThis.__weShortcutRequests.length === 0
    ) {
        return null;
    }
    const payload = {
        layerOps: globalThis.__weLayerOps,
        soundCommands: globalThis.__weSoundCommands,
        animations: animations,
        shortcuts: globalThis.__weShortcutRequests,
    };
    globalThis.__weLayerOps = [];
    globalThis.__weSoundCommands = [];
    globalThis.__weShortcutRequests = [];
    return JSON.stringify(payload);
};

globalThis.engine = {
    frametime: 1.0 / 60.0,
    runtime: 0.0,
    canvasSize: new Vec2(1920, 1080),
    screenResolution: new Vec2(1920, 1080),
    userProperties: {},
    AUDIO_RESOLUTION_16: 16,
    AUDIO_RESOLUTION_32: 32,
    AUDIO_RESOLUTION_64: 64,
    isDesktop() { return true; },
    isDesktopDevice() { return true; },
    isMobileDevice() { return false; },
    isWallpaper() { return true; },
    isScreensaver() { return false; },
    isRunningInEditor() { return false; },
    isLandscape() { return this.canvasSize.x >= this.canvasSize.y; },
    isPortrait() { return this.canvasSize.y > this.canvasSize.x; },
    openUserShortcut(name) {
        if (!globalThis.__weShortcutAllowed) {
            throw new Error('openUserShortcut needs a cursorClick, cursorDown or cursorUp event');
        }
        if (globalThis.__weShortcutUsed) {
            throw new Error('openUserShortcut can open one shortcut per click');
        }
        const key = String(name);
        const property = globalThis.engine.userProperties[key];
        if (!property || property.isbound !== true) return false;
        globalThis.__weShortcutUsed = true;
        globalThis.__weShortcutRequests.push(key);
        return true;
    },
    vram: 4096,
    get timeOfDay() {
        const d = new Date();
        return (d.getHours() * 3600 + d.getMinutes() * 60 + d.getSeconds() + d.getMilliseconds() * 0.001) / 86400.0;
    },
    registerAsset(path) { return String(path || ''); },
    registerAudioBuffers(resolution) {
        const n = resolution === 64 ? 64 : (resolution === 32 ? 32 : 16);
        const buf = {
            resolution: n,
            left: new Array(n).fill(0),
            right: new Array(n).fill(0),
            average: new Array(n).fill(0),
        };
        globalThis.__weAudioBuffers.push(buf);
        return buf;
    },
    setTimeout(cb, delayMs) {
        if (typeof cb !== 'function') return function() {};
        const id = globalThis.__weNextTimerId++;
        const triggerAt = globalThis.engine.runtime + Math.max(0, Number(delayMs) || 0) * 0.001;
        const entry = { id, cb, triggerAt, intervalSec: 0, cancelled: false };
        globalThis.__weTimers.push(entry);
        return function() { entry.cancelled = true; };
    },
    setInterval(cb, intervalMs) {
        if (typeof cb !== 'function') return function() {};
        const id = globalThis.__weNextTimerId++;
        const intervalSec = Math.max(0.001, (Number(intervalMs) || 1) * 0.001);
        const entry = {
            id,
            cb,
            triggerAt: globalThis.engine.runtime + intervalSec,
            intervalSec,
            cancelled: false,
        };
        globalThis.__weTimers.push(entry);
        return function() { entry.cancelled = true; };
    },
};

globalThis.input = {
    cursorWorldPosition: new Vec3(0, 0, 0),
    cursorScreenPosition: new Vec2(0, 0),
    cursorLeftDown: false,
};

if (typeof globalThis.console === 'undefined') {
    globalThis.console = {
        log() {},
        warn() {},
        error() {},
        info() {},
        debug() {},
    };
}

globalThis.__weTickFrame = function(frametime, runtime, cx, cy, cz) {
    globalThis.engine.frametime = frametime;
    globalThis.engine.runtime = runtime;
    globalThis.input.cursorWorldPosition.x = cx;
    globalThis.input.cursorWorldPosition.y = cy;
    globalThis.input.cursorWorldPosition.z = cz;
    const cw = Math.max(globalThis.engine.canvasSize.x || 1, 1);
    const ch = Math.max(globalThis.engine.canvasSize.y || 1, 1);
    globalThis.input.cursorScreenPosition.x = cx / cw;
    globalThis.input.cursorScreenPosition.y = cy / ch;

    for (let i = 0; i < globalThis.__weAnimations.length; i++) {
        globalThis.__weAnimations[i].__tick(Math.max(0, frametime));
    }

    const layers = globalThis.__weLayerList;
    for (let i = 0; i < layers.length; i++) {
        const l = layers[i];
        if (l.__texFrameCount > 1 && l.__texPlaying) {
            const dur = l.__texDuration > 0 ? l.__texDuration : 1.0;
            l.__texElapsed = (l.__texElapsed + Math.max(0, frametime)) % dur;
            if (l.__texControlled) {
                const fc = l.__texFrameCount | 0;
                const f = Math.min(fc - 1, Math.floor((l.__texElapsed / dur) * fc));
                if (l.__texFrame !== f) {
                    l.__texFrame = f;
                    globalThis.__weMutatedLayers[l.__key] = true;
                }
            }
        }
    }

    const timers = globalThis.__weTimers;
    if (timers.length > 0) {
        const remaining = [];
        for (let i = 0; i < timers.length; i++) {
            const t = timers[i];
            if (t.cancelled) continue;
            if (runtime >= t.triggerAt) {
                try { t.cb(); } catch (_) {}
                if (!t.cancelled && t.intervalSec > 0) {
                    t.triggerAt = runtime + t.intervalSec;
                    remaining.push(t);
                }
            } else {
                remaining.push(t);
            }
        }
        globalThis.__weTimers = remaining;
    }
};

globalThis.__weUpdateAudioBuffers = function(left64, right64) {
    const bufs = globalThis.__weAudioBuffers;
    for (let b = 0; b < bufs.length; b++) {
        const buf = bufs[b];
        const n = buf.resolution;
        const step = 64 / n;
        for (let i = 0; i < n; i++) {
            let l = 0, r = 0;
            for (let k = 0; k < step; k++) {
                const idx = i * step + k;
                l += left64[idx] || 0;
                r += right64[idx] || 0;
            }
            l /= step;
            r /= step;
            buf.left[i] = l;
            buf.right[i] = r;
            buf.average[i] = 0.5 * (l + r);
        }
    }
};

globalThis.__weHasAudioBuffers = function() {
    return globalThis.__weAudioBuffers.length > 0;
};

globalThis.__weHasMediaListeners = function() {
    for (let i = 0; i < globalThis.__weScripts.length; i++) {
        const rec = globalThis.__weScripts[i];
        if (rec && (rec.mediaPropertiesChanged || rec.mediaPlaybackChanged || rec.mediaTimelineChanged || rec.mediaStatusChanged || rec.mediaThumbnailChanged)) {
            return true;
        }
    }
    return false;
};

globalThis.__weDispatchMedia = function(propsEvent, playbackState, positionSec, durationSec, thumbnail) {
    const statusEvent = { enabled: true };
    const playbackEvent = {
        state: playbackState,
        isPlaying() { return playbackState === 1; },
        isPaused() { return playbackState === 2; },
        isStopped() { return playbackState === 0; },
    };
    const timelineEvent = {
        position: Number(positionSec) || 0,
        duration: Number(durationSec) || 0,
    };
    let thumbnailEvent = null;
    if (thumbnail) {
        const color = (c) => new Vec3(c[0], c[1], c[2]);
        thumbnailEvent = {
            hasThumbnail: thumbnail.hasThumbnail,
            primaryColor: color(thumbnail.primaryColor),
            secondaryColor: color(thumbnail.secondaryColor),
            tertiaryColor: color(thumbnail.tertiaryColor),
            textColor: color(thumbnail.textColor),
            highContrastColor: color(thumbnail.highContrastColor),
        };
    }
    for (let i = 0; i < globalThis.__weScripts.length; i++) {
        const rec = globalThis.__weScripts[i];
        if (!rec) continue;
        if (thumbnailEvent && rec.mediaThumbnailChanged) {
            try { rec.mediaThumbnailChanged(thumbnailEvent); } catch (_) {}
        }
        if (rec.mediaStatusChanged) {
            try { rec.mediaStatusChanged(statusEvent); } catch (_) {}
        }
        if (rec.mediaPropertiesChanged) {
            try { rec.mediaPropertiesChanged(propsEvent); } catch (_) {}
        }
        if (rec.mediaPlaybackChanged) {
            try { rec.mediaPlaybackChanged(playbackEvent); } catch (_) {}
        }
        if (rec.mediaTimelineChanged) {
            try { rec.mediaTimelineChanged(timelineEvent); } catch (_) {}
        }
    }
};

// `hits` says which layers are under the cursor: an object from layer name to boolean, `false` when
// the cursor is outside the wallpaper, or `null` when unknown. Layers the renderer cannot measure
// are missing from the object and count as hit.
globalThis.__weIsHit = function(rec, hits) {
    if (hits === false) return false;
    if (!hits || !rec.layer) return true;
    return hits[rec.layer.__key] !== false;
};

globalThis.__weIsHovered = function(rec, wx, wy, hits) {
    const measured = hits === false || (hits && rec.layer && rec.layer.__key in hits);
    return measured
        ? globalThis.__weIsHit(rec, hits)
        : globalThis.__weHitTestLayer(rec.layer, wx, wy);
};

globalThis.__weCursorEvent = function(wx, wy, wz) {
    return {
        worldPosition: new Vec3(wx, wy, wz),
        rawPosition: new Vec2(wx, wy),
    };
};

// Runs a press or release handler, the only places where `openUserShortcut` is allowed.
globalThis.__weRunPressHandler = function(handler, ev, canOpenShortcuts) {
    if (!handler) return;
    globalThis.__weShortcutAllowed = canOpenShortcuts;
    try { handler(ev); } catch (_) {}
    globalThis.__weShortcutAllowed = false;
};

globalThis.__weDispatchCursorDown = function(wx, wy, wz, hits) {
    globalThis.input.cursorLeftDown = true;
    globalThis.__weShortcutUsed = false;
    const ev = globalThis.__weCursorEvent(wx, wy, wz);
    for (let i = 0; i < globalThis.__weScripts.length; i++) {
        const rec = globalThis.__weScripts[i];
        if (!rec) continue;
        rec._pressed = globalThis.__weIsHit(rec, hits);
        rec._pressedAway = false;
        if (rec._pressed) globalThis.__weRunPressHandler(rec.cursorDown, ev, true);
    }
    // Games with a single control (Dino Run) can be played by pressing anywhere.
    const pressable = globalThis.__weScripts.filter(
        (rec) => rec && (rec.cursorDown || rec.cursorUp || rec.cursorClick)
    );
    if (hits !== false && pressable.length === 1 && !pressable[0]._pressed) {
        pressable[0]._pressedAway = true;
        globalThis.__weRunPressHandler(pressable[0].cursorDown, ev, false);
    }
};

globalThis.__weDispatchCursorUp = function(wx, wy, wz, hits) {
    globalThis.input.cursorLeftDown = false;
    const ev = globalThis.__weCursorEvent(wx, wy, wz);
    for (let i = 0; i < globalThis.__weScripts.length; i++) {
        const rec = globalThis.__weScripts[i];
        if (!rec) continue;
        const hit = globalThis.__weIsHit(rec, hits);
        const pressed = rec._pressed;
        const away = rec._pressedAway;
        rec._pressed = false;
        rec._pressedAway = false;
        if (hit || pressed || away) globalThis.__weRunPressHandler(rec.cursorUp, ev, !away);
        if (hit && pressed) globalThis.__weRunPressHandler(rec.cursorClick, ev, true);
    }
};

globalThis.__weHitTestLayer = function(layer, wx, wy) {
    if (!layer || !layer.origin) return true;
    const sz = layer.size;
    if (!sz || (sz.x <= 0 && sz.y <= 0)) return true;
    const sx = layer.scale ? Math.abs(layer.scale.x) : 1.0;
    const sy = layer.scale ? Math.abs(layer.scale.y) : 1.0;
    const hw = Math.abs(sz.x) * sx * 0.5;
    const hh = Math.abs(sz.y) * sy * 0.5;
    if (hw <= 0 || hh <= 0) return true;
    return Math.abs(wx - layer.origin.x) <= hw && Math.abs(wy - layer.origin.y) <= hh;
};

globalThis.__weDispatchCursorMove = function(wx, wy, wz, hits) {
    const ev = globalThis.__weCursorEvent(wx, wy, wz);
    for (let i = 0; i < globalThis.__weScripts.length; i++) {
        const rec = globalThis.__weScripts[i];
        if (!rec) continue;
        if (rec.cursorMove && (rec._pressed || globalThis.__weIsHit(rec, hits))) {
            try { rec.cursorMove(ev); } catch (_) {}
        }
        if (rec.cursorEnter || rec.cursorLeave) {
            const inside = globalThis.__weIsHovered(rec, wx, wy, hits);
            if (inside && !rec._hovered) {
                rec._hovered = true;
                if (rec.cursorEnter) {
                    try { rec.cursorEnter(ev); } catch (_) {}
                }
            } else if (!inside && rec._hovered) {
                rec._hovered = false;
                if (rec.cursorLeave) {
                    try { rec.cursorLeave(ev); } catch (_) {}
                }
            }
        }
    }
};

globalThis.__weHasCursorHandlers = function() {
    for (let i = 0; i < globalThis.__weScripts.length; i++) {
        const rec = globalThis.__weScripts[i];
        if (rec && (rec.cursorDown || rec.cursorUp || rec.cursorClick || rec.cursorMove || rec.cursorEnter || rec.cursorLeave)) {
            return true;
        }
    }
    return false;
};

globalThis.__weEvalInit = function(id, initialVal) {
    const rec = globalThis.__weScripts[id];
    if (!rec) return initialVal;
    let res = initialVal;
    if (rec.init) {
        const out = rec.init(initialVal);
        if (out !== undefined) res = out;
    }
    if (rec.applyUserProperties) {
        try { rec.applyUserProperties(globalThis.engine.userProperties || {}); } catch (_) {}
    }
    return res;
};

globalThis.__weEvalUpdate = function(id, currentVal) {
    const rec = globalThis.__weScripts[id];
    if (!rec || !rec.update) return currentVal;
    const res = rec.update(currentVal);
    return res === undefined ? currentVal : res;
};
"#;

/// Transforms Wallpaper Engine ES-module SceneScript source into an isolated
/// IIFE factory function `(function(thisLayer, thisScene, thisObject, __propOverrides) { ... })`.
#[must_use]
pub(crate) fn wrap_scenescript_factory(source: &str) -> String {
    let mut body = String::with_capacity(source.len() + 256);

    for raw_line in source.lines() {
        let trimmed = raw_line.trim_start();
        let indent = &raw_line[..raw_line.len() - trimmed.len()];

        // 1. Rewrite `import * as Name from 'Module';`
        if let Some(rest) = trimmed.strip_prefix("import ")
            && let Some(rewritten) = rewrite_import_statement(rest)
        {
            body.push_str(indent);
            body.push_str(&rewritten);
            body.push('\n');
            continue;
        }

        // 2. Strip leading `export ` on declarations (`export var`, `export let`, `export const`, `export function`, `export async function`)
        if let Some(rest) = trimmed.strip_prefix("export ") {
            let rest_trimmed = rest.trim_start();
            if rest_trimmed.starts_with("var ")
                || rest_trimmed.starts_with("let ")
                || rest_trimmed.starts_with("const ")
                || rest_trimmed.starts_with("function ")
                || rest_trimmed.starts_with("function(")
                || rest_trimmed.starts_with("class ")
                || rest_trimmed.starts_with("default ")
            {
                let cleaned = rest_trimmed
                    .strip_prefix("default ")
                    .unwrap_or(rest_trimmed);
                body.push_str(indent);
                body.push_str(cleaned);
                body.push('\n');
                continue;
            }
        }

        body.push_str(raw_line);
        body.push('\n');
    }

    format!(
        "(function(thisLayer, thisScene, thisObject, __propOverrides) {{\n\
         'use strict';\n\
         const createScriptProperties = function() {{ return globalThis.__createScriptPropertiesWithOverrides(__propOverrides); }};\n\
         {body}\n\
         if (typeof scriptProperties === 'object' && scriptProperties !== null && __propOverrides) {{\n\
             for (const __k in __propOverrides) {{\n\
                 if (Object.prototype.hasOwnProperty.call(__propOverrides, __k) && !Object.prototype.hasOwnProperty.call(scriptProperties, __k)) {{\n\
                     scriptProperties[__k] = __propOverrides[__k];\n\
                 }}\n\
             }}\n\
         }}\n\
         return {{\n\
             init: typeof init === 'function' ? init : null,\n\
             update: typeof update === 'function' ? update : null,\n\
             cursorDown: typeof cursorDown === 'function' ? cursorDown : null,\n\
             cursorUp: typeof cursorUp === 'function' ? cursorUp : null,\n\
             cursorClick: typeof cursorClick === 'function' ? cursorClick : null,\n\
             cursorMove: typeof cursorMove === 'function' ? cursorMove : null,\n\
             cursorEnter: typeof cursorEnter === 'function' ? cursorEnter : null,\n\
             cursorLeave: typeof cursorLeave === 'function' ? cursorLeave : null,\n\
             layer: thisLayer,\n\
             _hovered: false,\n\
             _pressed: false,\n\
             _pressedAway: false,\n\
             mediaPropertiesChanged: typeof mediaPropertiesChanged === 'function' ? mediaPropertiesChanged : null,\n\
             mediaPlaybackChanged: typeof mediaPlaybackChanged === 'function' ? mediaPlaybackChanged : null,\n\
             mediaTimelineChanged: typeof mediaTimelineChanged === 'function' ? mediaTimelineChanged : null,\n\
             mediaStatusChanged: typeof mediaStatusChanged === 'function' ? mediaStatusChanged : null,\n\
             mediaThumbnailChanged: typeof mediaThumbnailChanged === 'function' ? mediaThumbnailChanged : null,\n\
             applyUserProperties: typeof applyUserProperties === 'function' ? applyUserProperties : null,\n\
         }};\n\
         }})"
    )
}

fn rewrite_import_statement(rest: &str) -> Option<String> {
    let from_idx = rest.find(" from ")?;
    let spec = rest[..from_idx].trim();
    let module_part = rest[from_idx + 6..].trim().trim_end_matches(';').trim();
    let module_name = module_part.trim_matches(|c| c == '\'' || c == '"');

    if let Some(alias) = spec.strip_prefix("* as ") {
        let alias = alias.trim();
        return Some(format!(
            "const {alias} = globalThis.__WE_MODULES[{module_name:?}] || {{}};"
        ));
    }
    if spec.starts_with('{') && spec.ends_with('}') {
        return Some(format!(
            "const {spec} = globalThis.__WE_MODULES[{module_name:?}] || {{}};"
        ));
    }
    if !spec.is_empty() {
        return Some(format!(
            "const {spec} = globalThis.__WE_MODULES[{module_name:?}] || {{}};"
        ));
    }
    None
}
