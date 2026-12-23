# module functools
def reduce(function, values, *start):
    iterator = iter(values)
    if start:
        total = start[0]
    else:
        total = next(iterator, None)
    for value in iterator:
        total = function(total, value)
    return total

class partial:
    def __init__(self, func, *args, **keywords):
        self.func = func
        self.args = args
        self.keywords = keywords
    def __call__(self, *args, **keywords):
        return self.func(*self.args, *args, **{**self.keywords, **keywords})

def wraps(wrapped):
    def named(function):
        return function
    return named

def lru_cache(maxsize=128, typed=False):
    def caching(function):
        kept = {}
        def cached(*args, **keywords):
            key = (args, tuple(keywords.items()))
            if key in kept:
                return kept[key]
            value = function(*args, **keywords)
            if maxsize is not None and not callable(maxsize) and len(kept) >= maxsize:
                kept.popitem(last=False)
            kept[key] = value
            return value
        return cached
    if callable(maxsize):
        limit, maxsize = maxsize, 128
        return caching(limit)
    return caching

def cache(function):
    return lru_cache(None)(function)

def cmp_to_key(compare):
    class Key:
        def __init__(self, value):
            self.value = value
        def __lt__(self, other):
            return compare(self.value, other.value) < 0
        def __eq__(self, other):
            return compare(self.value, other.value) == 0
    return Key

return dict(reduce=reduce, partial=partial, wraps=wraps, lru_cache=lru_cache, cache=cache, cmp_to_key=cmp_to_key)
# module itertools
class chain:
    def __init__(self, *sources):
        self.values = joined(sources)
    def __iter__(self):
        return self.values
    def __next__(self):
        return next(self.values)
    @staticmethod
    def from_iterable(sources):
        return joined(sources)

def joined(sources):
    for source in sources:
        yield from source

def count(start=0, step=1):
    while True:
        yield start
        start += step

def cycle(values):
    kept = list(values)
    while kept:
        yield from kept

def repeat(value, times=None):
    while times is None or times > 0:
        yield value
        if times is not None:
            times -= 1

def islice(values, *bounds):
    start, stop, step = 0, None, 1
    if len(bounds) == 1:
        stop = bounds[0]
    elif len(bounds) == 2:
        start, stop = bounds
    else:
        start, stop, step = bounds
    start = start or 0
    step = step or 1
    if stop is not None and stop <= start:
        return
    wanted = start
    for at, value in enumerate(values):
        if at == wanted:
            yield value
            wanted += step
        if stop is not None and at + 1 >= stop:
            return

def zip_longest(*sources, fillvalue=None):
    iterators = [iter(source) for source in sources]
    end = object()
    while iterators:
        row = [next(iterator, end) for iterator in iterators]
        if all(value is end for value in row):
            return
        yield tuple(fillvalue if value is end else value for value in row)

def product(*sources, repeat=1):
    rows = [[]]
    for source in [list(source) for source in sources] * repeat:
        rows = [row + [value] for row in rows for value in source]
    for row in rows:
        yield tuple(row)

def chosen(values, size, start, is_repeating):
    if size == 0:
        yield ()
        return
    for at in range(start, len(values)):
        for rest in chosen(values, size - 1, at if is_repeating else at + 1, is_repeating):
            yield (values[at],) + rest

def combinations(values, size):
    return chosen(list(values), size, 0, False)

def combinations_with_replacement(values, size):
    return chosen(list(values), size, 0, True)

def permutations(values, size=None):
    values = list(values)
    if size is None:
        size = len(values)
    def ordered(left, size):
        if size == 0:
            yield ()
            return
        for at in range(len(left)):
            for rest in ordered(left[:at] + left[at + 1:], size - 1):
                yield (left[at],) + rest
    return ordered(values, size)

def accumulate(values, func=None, initial=None):
    is_first = initial is None
    total = initial
    if not is_first:
        yield total
    for value in values:
        if is_first:
            total, is_first = value, False
        elif func is None:
            total = total + value
        else:
            total = func(total, value)
        yield total

def groupby(values, key=None):
    group, known, is_first = [], None, True
    for value in values:
        found = value if key is None else key(value)
        if not is_first and found != known:
            yield known, iter(group)
            group = []
        known, is_first = found, False
        group.append(value)
    if not is_first:
        yield known, iter(group)

def takewhile(predicate, values):
    for value in values:
        if not predicate(value):
            return
        yield value

def dropwhile(predicate, values):
    is_dropping = True
    for value in values:
        if is_dropping and predicate(value):
            continue
        is_dropping = False
        yield value

def filterfalse(predicate, values):
    for value in values:
        if not (value if predicate is None else predicate(value)):
            yield value

def starmap(function, values):
    for row in values:
        yield function(*row)

def compress(values, selectors):
    for value, selector in zip(values, selectors):
        if selector:
            yield value

def pairwise(values):
    iterator = iter(values)
    before = next(iterator, None)
    for value in iterator:
        yield before, value
        before = value

def batched(values, size):
    batch = []
    for value in values:
        batch.append(value)
        if len(batch) == size:
            yield tuple(batch)
            batch = []
    if batch:
        yield tuple(batch)

def tee(values, count=2):
    kept = list(values)
    return tuple(iter(list(kept)) for _ in range(count))

return dict(chain=chain, count=count, cycle=cycle, repeat=repeat, islice=islice, zip_longest=zip_longest, product=product,
    combinations=combinations, combinations_with_replacement=combinations_with_replacement, permutations=permutations,
    accumulate=accumulate, groupby=groupby, takewhile=takewhile, dropwhile=dropwhile, filterfalse=filterfalse, starmap=starmap,
    compress=compress, pairwise=pairwise, batched=batched, tee=tee)
# module operator
def itemgetter(*keys):
    if len(keys) == 1:
        return lambda value: value[keys[0]]
    return lambda value: tuple(value[key] for key in keys)

def attrgetter(*names):
    def found(value, name):
        for part in name.split('.'):
            value = getattr(value, part)
        return value
    if len(names) == 1:
        return lambda value: found(value, names[0])
    return lambda value: tuple(found(value, name) for name in names)

def methodcaller(name, *args, **keywords):
    return lambda value: getattr(value, name)(*args, **keywords)

return dict(itemgetter=itemgetter, attrgetter=attrgetter, methodcaller=methodcaller,
    add=lambda a, b: a + b, sub=lambda a, b: a - b, mul=lambda a, b: a * b, truediv=lambda a, b: a / b,
    floordiv=lambda a, b: a // b, mod=lambda a, b: a % b, pow=lambda a, b: a ** b, neg=lambda a: -a,
    eq=lambda a, b: a == b, ne=lambda a, b: a != b, lt=lambda a, b: a < b, le=lambda a, b: a <= b,
    gt=lambda a, b: a > b, ge=lambda a, b: a >= b, not_=lambda a: not a, and_=lambda a, b: a & b,
    or_=lambda a, b: a | b, xor=lambda a, b: a ^ b, contains=lambda a, b: b in a, getitem=lambda a, b: a[b])
# module statistics
import math

class StatisticsError(ValueError):
    pass

def listed(values):
    values = list(values)
    if not values:
        raise StatisticsError('at least one data point is needed')
    return values

def mean(values):
    values = listed(values)
    return sum(values) / len(values)

def fmean(values):
    return float(mean(values))

def median(values):
    values = sorted(listed(values))
    middle = len(values) // 2
    if len(values) % 2:
        return values[middle]
    return (values[middle - 1] + values[middle]) / 2

def mode(values):
    values = listed(values)
    counts = {}
    for value in values:
        counts[value] = counts.get(value, 0) + 1
    return max(counts, key=counts.get)

def spread(values, less):
    values = listed(values)
    if len(values) <= less:
        raise StatisticsError('at least two data points are needed')
    middle = sum(values) / len(values)
    return sum((value - middle) ** 2 for value in values) / (len(values) - less)

def variance(values):
    return spread(values, 1)

def pvariance(values):
    return spread(values, 0)

def stdev(values):
    return math.sqrt(spread(values, 1))

def pstdev(values):
    return math.sqrt(spread(values, 0))

return dict(StatisticsError=StatisticsError, mean=mean, fmean=fmean, median=median, mode=mode, variance=variance,
    pvariance=pvariance, stdev=stdev, pstdev=pstdev)
# module collections
def namedtuple(typename, field_names, rename=False, defaults=()):
    if isinstance(field_names, str):
        field_names = field_names.replace(',', ' ').split()
    names = tuple(field_names)
    defaults = tuple(defaults or ())
    first_default = len(names) - len(defaults)
    class Row:
        def __init__(self, *args, **keywords):
            if len(args) > len(names):
                raise TypeError(f'{typename}() takes {len(names)} arguments but {len(args)} were given')
            for at, name in enumerate(names):
                if at < len(args):
                    setattr(self, name, args[at])
                elif name in keywords:
                    setattr(self, name, keywords[name])
                elif at >= first_default:
                    setattr(self, name, defaults[at - first_default])
                else:
                    raise TypeError(f"{typename}() missing the argument '{name}'")
        def _asdict(self):
            return {name: getattr(self, name) for name in names}
        def _replace(self, **changes):
            return Row(**{**self._asdict(), **changes})
    Row._fields = names
    Row.__name__ = typename
    return Row

return dict(namedtuple=namedtuple)
# module hashlib
digest_of = raw_digest

class Hash:
    def __init__(self, name, data=b''):
        self.name = name
        self.data = bytes(data)
    def update(self, data):
        self.data = self.data + data
    def copy(self):
        return Hash(self.name, self.data)
    def digest(self):
        return digest_of(self.name, self.data)
    def hexdigest(self):
        return self.digest().hex()

def new(name, data=b''):
    return Hash(name, data)

def named(name):
    return lambda data=b'', usedforsecurity=True: Hash(name, data)

return dict(new=new, md5=named('md5'), sha1=named('sha1'), sha224=named('sha224'), sha256=named('sha256'),
    sha384=named('sha384'), sha512=named('sha512'))
# module uuid
random_bytes = raw_random_bytes

class UUID:
    def __init__(self, hex=None, bytes=None, version=None):
        if bytes is not None:
            hex = bytes.hex()
        digits = hex.replace('urn:', '').replace('uuid:', '').strip('{}').replace('-', '').lower()
        if len(digits) != 32:
            raise ValueError('badly formed hexadecimal UUID string')
        self.hex = digits
    def __str__(self):
        h = self.hex
        return f'{h[:8]}-{h[8:12]}-{h[12:16]}-{h[16:20]}-{h[20:]}'
    def __repr__(self):
        return f"UUID('{self}')"
    def __eq__(self, other):
        return isinstance(other, UUID) and self.hex == other.hex
    def __lt__(self, other):
        return self.hex < other.hex
    def __hash__(self):
        return hash(self.hex)

def uuid4():
    made = list(random_bytes(16))
    made[6] = made[6] & 15 | 64
    made[8] = made[8] & 63 | 128
    return UUID(bytes=bytes(made))

return dict(UUID=UUID, uuid4=uuid4)
# module datetime
import time

MONTH_DAYS = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December']
DAYS = ['Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', 'Sunday']

def is_leap(year):
    return year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)

def days_in(year, month):
    return 29 if month == 2 and is_leap(year) else MONTH_DAYS[month - 1]

def ordinal(year, month, day):
    before = year - 1
    days = before * 365 + before // 4 - before // 100 + before // 400
    for number in range(1, month):
        days += days_in(year, number)
    return days + day

def of_ordinal(days):
    year = (days * 400) // 146097 + 1
    while ordinal(year, 1, 1) > days:
        year -= 1
    while ordinal(year + 1, 1, 1) <= days:
        year += 1
    left, month = days - ordinal(year, 1, 1), 1
    while left >= days_in(year, month):
        left -= days_in(year, month)
        month += 1
    return year, month, left + 1

class timedelta:
    def __init__(self, days=0, seconds=0, microseconds=0, milliseconds=0, minutes=0, hours=0, weeks=0):
        whole = round((weeks * 7 + days) * 86400000000 + (hours * 3600 + minutes * 60 + seconds) * 1000000 + milliseconds * 1000 + microseconds)
        self.whole = whole
        self.days = whole // 86400000000
        self.seconds = whole % 86400000000 // 1000000
        self.microseconds = whole % 1000000
    def total_seconds(self):
        return self.whole / 1000000
    def __add__(self, other):
        if isinstance(other, timedelta):
            return timedelta(microseconds=self.whole + other.whole)
        return other + self
    def __sub__(self, other):
        return timedelta(microseconds=self.whole - other.whole)
    def __neg__(self):
        return timedelta(microseconds=-self.whole)
    def __abs__(self):
        return timedelta(microseconds=abs(self.whole))
    def __mul__(self, times):
        return timedelta(microseconds=self.whole * times)
    def __rmul__(self, times):
        return self * times
    def __truediv__(self, by):
        if isinstance(by, timedelta):
            return self.whole / by.whole
        return timedelta(microseconds=self.whole / by)
    def __floordiv__(self, by):
        if isinstance(by, timedelta):
            return self.whole // by.whole
        return timedelta(microseconds=self.whole // by)
    def __bool__(self):
        return self.whole != 0
    def __eq__(self, other):
        return isinstance(other, timedelta) and self.whole == other.whole
    def __lt__(self, other):
        return self.whole < other.whole
    def __le__(self, other):
        return self.whole <= other.whole
    def __hash__(self):
        return hash(self.whole)
    def __str__(self):
        shown = f'{self.seconds // 3600}:{self.seconds // 60 % 60:02d}:{self.seconds % 60:02d}'
        if self.microseconds:
            shown += f'.{self.microseconds:06d}'
        if self.days:
            shown = f"{self.days} day{'' if abs(self.days) == 1 else 's'}, {shown}"
        return shown
    def __repr__(self):
        return f'datetime.timedelta(days={self.days}, seconds={self.seconds}, microseconds={self.microseconds})'

class timezone:
    def __init__(self, offset, name=None):
        self.offset = offset
        self.name = name
    def utcoffset(self, moment):
        return self.offset
    def tzname(self, moment):
        return str(self)
    def __eq__(self, other):
        return isinstance(other, timezone) and self.offset == other.offset
    def __hash__(self):
        return hash(self.offset)
    def __str__(self):
        if self.name:
            return self.name
        return 'UTC' if not self.offset else 'UTC' + offset_text(self.offset)

timezone.utc = timezone(timedelta(0), 'UTC')

def offset_text(offset, mark=':'):
    minutes = offset.whole // 60000000
    size = abs(minutes)
    return f"{'-' if minutes < 0 else '+'}{size // 60:02d}{mark}{size % 60:02d}"

def shown_as(value, pattern):
    out, at = [], 0
    hour = getattr(value, 'hour', 0)
    while at < len(pattern):
        letter = pattern[at]
        at += 1
        if letter != '%' or at >= len(pattern):
            out.append(letter)
            continue
        letter = pattern[at]
        at += 1
        is_date = hasattr(value, 'year')
        day = value.weekday() if is_date else 0
        if letter == 'Y': out.append(f'{value.year:04d}')
        elif letter == 'y': out.append(f'{value.year % 100:02d}')
        elif letter == 'm': out.append(f'{value.month:02d}')
        elif letter == 'd': out.append(f'{value.day:02d}')
        elif letter == 'H': out.append(f'{hour:02d}')
        elif letter == 'I': out.append(f'{(hour + 11) % 12 + 1:02d}')
        elif letter == 'M': out.append(f"{getattr(value, 'minute', 0):02d}")
        elif letter == 'S': out.append(f"{getattr(value, 'second', 0):02d}")
        elif letter == 'f': out.append(f"{getattr(value, 'microsecond', 0):06d}")
        elif letter == 'p': out.append('AM' if hour < 12 else 'PM')
        elif letter == 'j': out.append(f'{ordinal(value.year, value.month, value.day) - ordinal(value.year, 1, 1) + 1:03d}')
        elif letter == 'A': out.append(DAYS[day])
        elif letter == 'a': out.append(DAYS[day][:3])
        elif letter == 'B': out.append(MONTHS[value.month - 1])
        elif letter == 'b': out.append(MONTHS[value.month - 1][:3])
        elif letter == 'w': out.append(str((day + 1) % 7))
        elif letter == 'u': out.append(str(day + 1))
        elif letter == 'V': out.append(f'{value.isocalendar()[1]:02d}')
        elif letter == 'G': out.append(str(value.isocalendar()[0]))
        elif letter == 'F': out.append(shown_as(value, '%Y-%m-%d'))
        elif letter == 'T': out.append(shown_as(value, '%H:%M:%S'))
        elif letter == 'z': out.append(offset_text(value.tzinfo.utcoffset(value), '') if getattr(value, 'tzinfo', None) else '')
        elif letter == 'Z': out.append(value.tzinfo.tzname(value) if getattr(value, 'tzinfo', None) else '')
        elif letter == '%': out.append('%')
        else: out.append('%' + letter)
    return ''.join(out)

def read_as(text, pattern):
    found, at, place = {}, 0, 0
    def bad():
        return ValueError(f"time data {text!r} does not match format {pattern!r}")
    while place < len(pattern):
        letter = pattern[place]
        place += 1
        if letter != '%':
            if letter.isspace():
                while at < len(text) and text[at].isspace():
                    at += 1
                continue
            if at >= len(text) or text[at] != letter:
                raise bad()
            at += 1
            continue
        letter = pattern[place]
        place += 1
        widths = {'Y': 4, 'y': 2, 'm': 2, 'd': 2, 'H': 2, 'I': 2, 'M': 2, 'S': 2, 'f': 6, 'j': 3}
        if letter in widths:
            start = at
            while at < len(text) and at - start < widths[letter] and text[at].isdigit():
                at += 1
            if at == start:
                raise bad()
            found[letter] = text[start:at]
        elif letter in 'bB' or letter in 'aA':
            names = MONTHS if letter in 'bB' else DAYS
            for number, name in enumerate(names):
                name = name if letter in 'BA' else name[:3]
                if text[at:at + len(name)].lower() == name.lower():
                    found['m' if letter in 'bB' else 'a'] = str(number + 1)
                    at += len(name)
                    break
            else:
                raise bad()
        elif letter == 'p':
            found['p'] = text[at:at + 2].upper()
            at += 2
        elif letter == 'z':
            if text[at:at + 1] == 'Z':
                found['z'] = timedelta(0)
                at += 1
            else:
                sign = -1 if text[at:at + 1] == '-' else 1
                digits = text[at + 1:at + 6].replace(':', '')[:4]
                if len(digits) != 4 or not digits.isdigit():
                    raise bad()
                at += 6 if ':' in text[at + 1:at + 6] else 5
                found['z'] = timedelta(minutes=sign * (int(digits[:2]) * 60 + int(digits[2:])))
        elif letter == '%' and text[at:at + 1] == '%':
            at += 1
        else:
            raise ValueError(f"'{letter}' is a bad directive in format {pattern!r}")
    if at != len(text):
        raise ValueError(f'unconverted data remains: {text[at:]}')
    year = int(found.get('Y', 1900))
    if 'y' in found:
        year = int(found['y']) + (2000 if int(found['y']) < 69 else 1900)
    hour = int(found.get('H', found.get('I', 0)))
    if 'p' in found:
        hour = hour % 12 + (12 if found['p'] == 'PM' else 0)
    zone = timezone(found['z']) if 'z' in found else None
    return datetime(year, int(found.get('m', 1)), int(found.get('d', 1)), hour, int(found.get('M', 0)), int(found.get('S', 0)),
        int(found.get('f', '0').ljust(6, '0')), zone)

class date:
    def __init__(self, year, month, day):
        if not 1 <= month <= 12:
            raise ValueError('month must be in 1..12')
        if not 1 <= year <= 9999:
            raise ValueError(f'year {year} is out of range')
        if not 1 <= day <= days_in(year, month):
            raise ValueError('day is out of range for month')
        self.year, self.month, self.day = year, month, day
    @classmethod
    def today(cls):
        return datetime.now().date()
    @classmethod
    def fromordinal(cls, days):
        return date(*of_ordinal(days))
    @classmethod
    def fromisoformat(cls, text):
        return read_as(text, '%Y-%m-%d').date()
    def toordinal(self):
        return ordinal(self.year, self.month, self.day)
    def weekday(self):
        return (ordinal(self.year, self.month, self.day) + 6) % 7
    def isoweekday(self):
        return self.weekday() + 1
    def isocalendar(self):
        days = ordinal(self.year, self.month, self.day)
        year = of_ordinal(days - self.weekday() + 3)[0]
        first = ordinal(year, 1, 4)
        start = first - (first + 6) % 7
        return year, (days - start) // 7 + 1, self.weekday() + 1
    def replace(self, year=None, month=None, day=None):
        return date(year or self.year, month or self.month, day or self.day)
    def strftime(self, pattern):
        return shown_as(self, pattern)
    def __format__(self, pattern):
        return shown_as(self, pattern) if pattern else str(self)
    def isoformat(self):
        return shown_as(self, '%Y-%m-%d')
    def __str__(self):
        return self.isoformat()
    def __repr__(self):
        return f'datetime.date({self.year}, {self.month}, {self.day})'
    def __add__(self, other):
        return date.fromordinal(self.toordinal() + other.days)
    def __radd__(self, other):
        return self + other
    def __sub__(self, other):
        if isinstance(other, timedelta):
            return date.fromordinal(self.toordinal() - other.days)
        return timedelta(days=self.toordinal() - other.toordinal())
    def __eq__(self, other):
        return isinstance(other, date) and not isinstance(other, datetime) and self.toordinal() == other.toordinal()
    def __lt__(self, other):
        return self.toordinal() < other.toordinal()
    def __le__(self, other):
        return self.toordinal() <= other.toordinal()
    def __hash__(self):
        return self.toordinal()

class time_of_day:
    def __init__(self, hour=0, minute=0, second=0, microsecond=0, tzinfo=None):
        if not (0 <= hour < 24 and 0 <= minute < 60 and 0 <= second < 60):
            raise ValueError('the time is out of range')
        self.hour, self.minute, self.second, self.microsecond, self.tzinfo = hour, minute, second, microsecond, tzinfo
    def strftime(self, pattern):
        return shown_as(self, pattern)
    def isoformat(self):
        return shown_as(self, '%H:%M:%S') + (f'.{self.microsecond:06d}' if self.microsecond else '')
    def __str__(self):
        return self.isoformat()
    def __repr__(self):
        return f'datetime.time({self.hour}, {self.minute}, {self.second}, {self.microsecond})'
    def parts(self):
        return self.hour, self.minute, self.second, self.microsecond
    def __eq__(self, other):
        return isinstance(other, time_of_day) and self.parts() == other.parts()
    def __lt__(self, other):
        return self.parts() < other.parts()
    def __hash__(self):
        return hash(self.parts())

class datetime(date):
    def __init__(self, year, month, day, hour=0, minute=0, second=0, microsecond=0, tzinfo=None):
        super().__init__(year, month, day)
        if not 0 <= hour < 24:
            raise ValueError('hour must be in 0..23')
        if not 0 <= minute < 60:
            raise ValueError('minute must be in 0..59')
        if not 0 <= second < 60:
            raise ValueError('second must be in 0..59')
        self.hour, self.minute, self.second, self.microsecond, self.tzinfo = hour, minute, second, microsecond, tzinfo
    @classmethod
    def of_whole(cls, whole, zone=None):
        days, left = whole // 86400000000, whole % 86400000000
        year, month, day = of_ordinal(days)
        return datetime(year, month, day, left // 3600000000, left // 60000000 % 60, left // 1000000 % 60, left % 1000000, zone)
    @classmethod
    def fromtimestamp(cls, seconds, tz=None):
        whole = ordinal(1970, 1, 1) * 86400000000 + round(seconds * 1000000)
        return datetime.of_whole(whole + (tz.utcoffset(None).whole if tz else 0), tz)
    @classmethod
    def utcfromtimestamp(cls, seconds):
        return datetime.fromtimestamp(seconds)
    @classmethod
    def now(cls, tz=None):
        return datetime.fromtimestamp(time.time(), tz)
    @classmethod
    def utcnow(cls):
        return datetime.now()
    @classmethod
    def today(cls):
        return datetime.now()
    @classmethod
    def combine(cls, day, moment):
        return datetime(day.year, day.month, day.day, moment.hour, moment.minute, moment.second, moment.microsecond, moment.tzinfo)
    @classmethod
    def strptime(cls, text, pattern):
        return read_as(text, pattern)
    @classmethod
    def fromisoformat(cls, text):
        text = text.replace('Z', '+00:00')
        day, rest = text[:10], text[11:]
        pattern = '%Y-%m-%d'
        if rest:
            zone = max(rest.rfind('+'), rest.rfind('-'))
            clock, offset = (rest[:zone], rest[zone:]) if zone >= 0 else (rest, '')
            if len(offset) == 3:
                offset += ':00'
            pattern += ' ' + ['%H', '%H:%M', '%H:%M:%S'][min(clock.count(':'), 2)] + ('.%f' if '.' in clock else '') + ('%z' if offset else '')
            return read_as(f'{day} {clock}{offset}', pattern)
        return read_as(day, pattern)
    def whole(self):
        days = ordinal(self.year, self.month, self.day)
        return days * 86400000000 + (self.hour * 3600 + self.minute * 60 + self.second) * 1000000 + self.microsecond
    def moment(self):
        return self.whole() - (self.tzinfo.utcoffset(self).whole if self.tzinfo else 0)
    def date(self):
        return date(self.year, self.month, self.day)
    def time(self):
        return time_of_day(self.hour, self.minute, self.second, self.microsecond)
    def timestamp(self):
        return (self.moment() - ordinal(1970, 1, 1) * 86400000000) / 1000000
    def utcoffset(self):
        return self.tzinfo.utcoffset(self) if self.tzinfo else None
    def astimezone(self, tz=None):
        tz = tz or timezone.utc
        return datetime.of_whole(self.moment() + tz.utcoffset(None).whole, tz)
    def replace(self, **changes):
        kept = dict(year=self.year, month=self.month, day=self.day, hour=self.hour, minute=self.minute, second=self.second,
            microsecond=self.microsecond, tzinfo=self.tzinfo)
        return datetime(**{**kept, **changes})
    def isoformat(self, sep='T'):
        shown = shown_as(self, f'%Y-%m-%d{sep}%H:%M:%S')
        if self.microsecond:
            shown += f'.{self.microsecond:06d}'
        return shown + (offset_text(self.tzinfo.utcoffset(self)) if self.tzinfo else '')
    def __str__(self):
        return self.isoformat(' ')
    def __repr__(self):
        return f'datetime.datetime({self.year}, {self.month}, {self.day}, {self.hour}, {self.minute}, {self.second}, {self.microsecond})'
    def __add__(self, other):
        return datetime.of_whole(self.whole() + other.whole, self.tzinfo)
    def __sub__(self, other):
        if isinstance(other, timedelta):
            return datetime.of_whole(self.whole() - other.whole, self.tzinfo)
        return timedelta(microseconds=self.moment() - other.moment())
    def __eq__(self, other):
        return isinstance(other, datetime) and self.moment() == other.moment()
    def __lt__(self, other):
        return self.moment() < other.moment()
    def __le__(self, other):
        return self.moment() <= other.moment()
    def __hash__(self):
        return hash(self.moment())

date.min, date.max = date(1, 1, 1), date(9999, 12, 31)
datetime.min, datetime.max = datetime(1, 1, 1), datetime(9999, 12, 31, 23, 59, 59, 999999)
time_of_day.__name__ = 'time'
return dict(date=date, datetime=datetime, time=time_of_day, timedelta=timedelta, timezone=timezone, UTC=timezone.utc,
    MINYEAR=1, MAXYEAR=9999)
# module plpy
run_query, query_check, report = raw_run_query, raw_query_check, raw_report
subtransaction_begin, subtransaction_end = raw_subtransaction_begin, raw_subtransaction_end
Error, Fatal, SPIError = raw_Error, raw_Fatal, raw_SPIError

class PLyResult:
    def __init__(self, answer):
        self.command, self.processed, self.names, self.types, self.rows = answer
    def __len__(self):
        return len(self.rows)
    def __getitem__(self, at):
        return self.rows[at]
    def __setitem__(self, at, row):
        self.rows[at] = row
    def __iter__(self):
        return iter(self.rows)
    def __bool__(self):
        return len(self.rows) > 0
    def nrows(self):
        return self.processed
    def status(self):
        return STATUS.get(self.command, 4)
    def described(self, values):
        if values is None:
            raise Error('command did not produce a result set')
        return values
    def colnames(self):
        return self.described(self.names)
    def coltypes(self):
        return self.described(self.names) and self.types
    def coltypmods(self):
        return [-1 for _ in self.described(self.names)]
    def __str__(self):
        return f'<PLyResult status={self.status()} nrows={self.nrows()} rows={self.rows!r}>'

STATUS = {'SELECT': 5, 'VALUES': 5, 'WITH': 5, 'INSERT': 7, 'DELETE': 8, 'UPDATE': 9, 'MERGE': 18}

class PLyPlan:
    def execute(self, arguments=None, limit=0):
        return execute(self, arguments, limit)
    def cursor(self, arguments=None):
        return cursor(self, arguments)
    def status(self):
        return True

def planned(sql, types):
    plan = PLyPlan()
    setattr(plan, '*plan*', sql)
    setattr(plan, '*types*', types)
    return plan

def prepare(query, argtypes=None):
    if not isinstance(query, str):
        raise TypeError('plpy.prepare() needs the text of a statement')
    types = list(argtypes or [])
    query_check(query)
    return planned(query, types)

def answered(query, arguments, limit):
    if isinstance(query, PLyPlan):
        types = getattr(query, '*types*')
        arguments = list(arguments or [])
        if len(arguments) != len(types):
            raise TypeError(f'Expected sequence of {len(types)} argument{"" if len(types) == 1 else "s"}, got {len(arguments)}: {arguments!r}')
        return PLyResult(run_query(getattr(query, '*plan*'), arguments, types, limit))
    if not isinstance(query, str):
        raise Error('plpy.execute expected a query or a plan')
    return PLyResult(run_query(query, [], [], limit))

def execute(query, arguments=None, limit=0):
    if isinstance(query, str) and isinstance(arguments, int):
        arguments, limit = None, arguments
    return answered(query, arguments, limit)

class PLyCursor:
    def __init__(self, rows):
        self.rows = rows
        self.at = 0
        self.is_open = True
    def check(self):
        if not self.is_open:
            raise ValueError('fetch from a closed cursor')
    def __iter__(self):
        return self
    def __next__(self):
        if not self.is_open:
            raise ValueError('iterating a closed cursor')
        if self.at >= len(self.rows):
            raise StopIteration
        self.at += 1
        return self.rows[self.at - 1]
    def fetch(self, count):
        self.check()
        rows = self.rows[self.at:self.at + count]
        self.at += len(rows)
        return rows
    def close(self):
        self.is_open = False
        self.rows = []

def cursor(query, arguments=None):
    return PLyCursor(answered(query, arguments, 0).rows)

class PLySubtransaction:
    def __init__(self):
        self.state = 0
    def __enter__(self):
        if self.state:
            raise ValueError('this subtransaction has already been entered' if self.state == 1 else 'this subtransaction has already been exited')
        subtransaction_begin()
        self.state = 1
        return self
    def __exit__(self, kind, value, trace):
        if self.state != 1:
            raise ValueError('this subtransaction has not been entered' if self.state == 0 else 'this subtransaction has already been exited')
        self.state = 2
        subtransaction_end(kind is None)
        return False
    def enter(self):
        return self.__enter__()
    def exit(self, kind=None, value=None, trace=None):
        return self.__exit__(kind, value, trace)

def told(level):
    def tell(*message, **more):
        text = more.pop('message', None)
        if text is None:
            text = str(message[0]) if len(message) == 1 else str(message)
        report(level, text, more.get('detail'), more.get('hint'), more.get('sqlstate'))
    return tell

def failed(kind):
    def fail(*message, **more):
        text = more.pop('message', None)
        if text is None:
            text = str(message[0]) if len(message) == 1 else str(message)
        raise kind(text, **{name: str(value) for name, value in more.items() if value is not None})
    return fail

def refused():
    raise Error('invalid transaction termination', sqlstate='2D000')

return dict(execute=execute, prepare=prepare, cursor=cursor, subtransaction=PLySubtransaction, restored_plan=planned,
    debug=told('debug'), log=told('log'), info=told('info'), notice=told('notice'), warning=told('warning'),
    error=failed(Error), fatal=failed(Fatal), commit=refused, rollback=refused,
    quote_literal=raw_quote_literal, quote_nullable=raw_quote_nullable, quote_ident=raw_quote_ident,
    Error=Error, Fatal=Fatal, SPIError=SPIError)
