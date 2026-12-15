<img src="static/favicon.svg" width="96" height="96" alt="Logo ferroping">

# ferroping

**Giám sát cron job tự host: lựa chọn thay thế Healthchecks.io nhẹ và nhanh, viết bằng Rust**

[English](README.md)

<p align="center"><img src="docs/assets/dashboard.gif" width="800" alt="Dashboard của ferroping: danh sách check, một check bị lỗi kèm nội dung tác vụ gửi, bộ lọc theo tag và một channel Telegram"></p>

ferroping là công cụ **giám sát heartbeat** (còn gọi là *dead man's switch*) cho
mọi thứ chạy theo lịch: cron job, backup, dump cơ sở dữ liệu, pipeline ETL và xử
lý dữ liệu, worker hàng đợi, CI chạy định kỳ, Kubernetes CronJob, systemd timer.

Mỗi tác vụ gửi một request HTTP ("ping") tới ferroping khi chạy. Nếu ping không
đến đúng hạn, hoặc tác vụ báo lỗi, ferroping cảnh báo cho bạn qua Telegram,
Slack, Discord hoặc webhook. Công cụ giám sát uptime chỉ phát hiện dịch vụ bị
sập; ferroping phát hiện tác vụ **âm thầm ngừng chạy**.

```sh
# cuối một cron job: ping khi thành công, báo lỗi nếu thất bại
0 3 * * * backup.sh && curl -fsS -m 10 https://ferroping.example.com/ping/<key> \
                    || curl -fsS -m 10 https://ferroping.example.com/ping/<key>/fail
```

### Vì sao chọn ferroping

- **Dùng thay ngay cho URL ping của Healthchecks.io.** `/ping/<uuid>`, `/start`,
  `/fail`, `/<exit-code>` và `/log` hoạt động như Healthchecks: chuyển check sang
  với UUID cũ và chỉ cần đổi host trong script
  ([cách làm](#chuyển-từ-healthchecks-sang)).
- **Một file chạy nhỏ, không cần dựng thêm gì.** Một binary tĩnh (hoặc image
  container 18,6 MB) kèm sẵn SQLite: không Postgres, không Redis, không runtime
  Python. Khoảng 15 MB RAM với 10 000 check.
- **Nhanh trên máy chủ nhỏ.** 20 000 đến 31 000 ping được lưu mỗi giây trên một
  CPU qua HTTP thường, khoảng 14 600 với TLS ([số đo](#hiệu-năng)).
- **Không báo động nhầm sau khi chính nó gián đoạn.** Sau khi khởi động lại hoặc
  quá tải, ferroping chờ thêm một khoảng grace rồi mới báo check down, nên bạn
  không bị dội cảnh báo vì những ping nó lỡ mất.
- **Không mất cảnh báo.** Cảnh báo đi qua một outbox bền vững và được gửi lại
  với backoff qua các lần khởi động lại và khi API chat chập chờn.

## Tính năng

- **API ping tương thích Healthchecks**: `/ping/<ping-key>`, `/start`, `/fail`,
  `/log`, `/<mã-thoát>`, kèm `rid` cho các lần chạy song song.
- **Lịch theo chu kỳ hoặc theo cron**, cron theo múi giờ bất kỳ, có thời gian ân hạn.
- **Đo thời gian chạy** tính từ ping `start` đến ping kết thúc.
- **Thông báo** qua Telegram, Slack, Discord và webhook. Cảnh báo được ghi vào
  một hàng đợi bền vững (outbox) và được thử lại với backoff, nên khởi động lại
  hay API chat chập chờn cũng không làm mất cảnh báo.
- **Dashboard web** (render phía server, không cần build JavaScript) và **REST API**.
- **Chạy độc lập** (HTTP thường, TLS từ file, hoặc tự lấy chứng chỉ Let's
  Encrypt) **hoặc sau bất kỳ reverse proxy nào** (Caddy, nginx, Traefik,
  Cloudflare Tunnel…). Cũng có thể lắng nghe qua Unix socket.
- **`/metrics`** theo định dạng Prometheus và **`/livez`** và **`/readyz`** cho việc khởi động lại và load balancer.
  Ngoài bộ đếm ping và writer, nó còn có các metric để cảnh báo về chính ferroping:
  `ferroping_build_info`, `ferroping_writer_failing`, `ferroping_merge_failing`,
  `ferroping_ping_number_conflicts_total`, `ferroping_flip_commit_delay_max_seconds`,
  `ferroping_writer_last_batch_timestamp_seconds`, `ferroping_writer_batch_seconds_sum`/`_count`,
  `ferroping_outbox_oldest_pending_age_seconds`, `ferroping_db_size_bytes`, `ferroping_db_wal_size_bytes`,
  `ferroping_process_open_fds` (chỉ Linux) và `ferroping_metrics_scrape_errors_total`.
  Series nào có truy vấn lỗi trong lúc scrape sẽ bị bỏ qua (không bao giờ ghi `-1`) và được đếm ở metric cuối.
  Rule mẫu: [`examples/prometheus-alerts.yml`](examples/prometheus-alerts.yml).
- **Gọn nhẹ**: image container 18.6 MB, khoảng 15 MB RAM với 10.000 check.

## Bắt đầu nhanh

### Docker

**Trên server, hãy dùng bộ cài (deploy kit).** Mỗi bản phát hành đính kèm
`ferroping-deploy-vX.Y.Z.tar.gz`. `setup.sh` trong đó hỏi ferroping chạy theo kiểu nào
(sau Caddy, nginx hay proxy khác, chạy trong Docker hoặc trên host; hoặc chạy độc lập
với chứng chỉ Let's Encrypt), ghi `.env` (bí mật ngẫu nhiên) và `docker-compose.yml`,
chạy container, rồi in cấu hình để dán vào proxy. Chạy lại bằng một bộ cài mới hơn thì
nó nâng cấp bản đang chạy. Chi tiết: [`deploy/README.md`](deploy/README.md).

```sh
VERSION=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/keibuii/ferroping/releases/latest | sed 's|.*/||')
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/ferroping-deploy-$VERSION.tar.gz"
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf "ferroping-deploy-$VERSION.tar.gz"
cd "ferroping-deploy-$VERSION" && ./setup.sh
```

Đầu tiên script hỏi thư mục cài (thư mục nào cũng được, ví dụ `~/ferroping` hay
`/opt/ferroping`) rồi tự chép bộ cài vào đó. Về sau, chạy `./update.sh` trong thư mục
đó để cập nhật ferroping. Chạy bằng sudo, hoặc bằng user thuộc group `docker`: xem
[`deploy/README.md`](deploy/README.md#with-sudo-or-as-a-member-of-the-docker-group).

**Để chạy thử trên máy**, hoặc tự viết file Compose, đây là mức tối thiểu
(`docker-compose.yml`, rồi `docker compose up -d`):

```yaml
name: ferroping
services:
  ferroping:
    image: ghcr.io/keibuii/ferroping:latest
    container_name: ferroping
    restart: unless-stopped
    ports:
      - "127.0.0.1:7464:7464"
    environment:
      FERROPING_BASE_URL: "http://localhost:7464"
      FERROPING_ADMIN_PASSWORD: "change-me"
      FERROPING_API_KEY: "change-me-too"
    volumes:
      - ferroping-data:/data
    stop_grace_period: 30s
volumes:
  ferroping-data:
    name: ferroping-data
```

Mở <http://localhost:7464>, đăng nhập, tạo một check và sao chép URL ping của nó.

`stop_grace_period: 30s` cho ferroping đủ thời gian ghi nốt các ping còn trong hàng đợi
khi dừng (mặc định của Docker là 10 s). Image chạy dưới user `65532`, không phải root.
Volume có tên (như trên) tự có đúng chủ sở hữu. Nếu muốn dùng một thư mục trên máy host,
hãy giao nó cho user đó trước, rồi mount nó thay cho volume (`- /srv/ferroping:/data`):

```sh
sudo mkdir -p /srv/ferroping && sudo chown 65532:65532 /srv/ferroping
```

Khi chạy thử cục bộ như vậy, ferroping ghi hai cảnh báo lúc khởi động và cả hai đều bình thường: `base_url` trỏ về chính máy này (loopback) trong khi container lắng nghe trên mọi địa chỉ, và cookie phiên không được đặt cờ `Secure` vì `base_url` là `http://` thuần. Cả hai biến mất khi `FERROPING_BASE_URL` là một URL `https://` thật, như trong triển khai thực tế (xem [Triển khai](#triển-khai)).

### File chạy

Tải bản phát hành cho Linux (x86_64 / arm64, musl tĩnh) ở
[Releases](https://github.com/KeiBuii/ferroping/releases), hoặc tự build:

```sh
cargo install --git https://github.com/KeiBuii/ferroping
FERROPING_ADMIN_PASSWORD=change-me ferroping
```

File chạy gửi thông báo qua HTTPS bằng chứng chỉ CA của hệ điều hành. Trên máy không có chứng chỉ nào, nó dùng bộ chứng chỉ CA của Mozilla gói sẵn trong file chạy và ghi một cảnh báo lúc khởi động: bộ này chỉ mới bằng thời điểm phát hành, nên hãy cài gói `ca-certificates` hoặc trỏ `SSL_CERT_FILE` tới một file chứng chỉ CA. Image Docker đã có sẵn.

`ferroping check-config` in ra cấu hình đang dùng (đã che các giá trị bí mật) rồi in mỗi cảnh báo trên một dòng `warning:` cho các thiết lập hợp lệ nhưng có thể sai (ví dụ chưa đặt `admin_password` hay `api_key`, hoặc `base_url` là loopback trong khi `listen` mở ra ngoài). Lệnh thoát với mã 1 nếu cấu hình không hợp lệ.

`ferroping init-config` ghi hai file vào thư mục hiện tại, cả hai có quyền 0600 và
không bao giờ ghi đè file có sẵn:

- `ferroping.toml`: đủ mọi key, mỗi key đặt giá trị mặc định và có chú thích. Không
  chứa giá trị bí mật, nên có thể chia sẻ hoặc đưa vào git.
- `ferroping.env`: các giá trị bí mật, gồm mật khẩu dashboard và API key được sinh
  ngẫu nhiên, để dùng với `docker --env-file`, `env_file` của Compose hoặc
  `EnvironmentFile` của systemd. ferroping không tự đọc file này. Đừng đưa nó vào git.
  [`examples/ferroping.env.example`](examples/ferroping.env.example) là file mẫu
  tương tự để tự điền tay.

Sửa hai file đó, rồi chạy `ferroping --config ferroping.toml` sau khi đã nạp file env.
Đặt tên khác: `ferroping init-config /etc/ferroping/ferroping.toml --env-file
/etc/ferroping/env`. `--stdout` in file cấu hình ra màn hình và không ghi file nào,
dùng cho image Docker vốn không có thư mục ghi được:
`docker run --rm ghcr.io/keibuii/ferroping:latest init-config --stdout > ferroping.toml`.
Image Docker đặt sẵn `FERROPING_LISTEN` và `FERROPING_DATA_DIR`, nên hai biến này ghi
đè `listen` và `data_dir` trong file.

### Gửi ping

```sh
# ở cuối một cron job
curl -fsS -m 10 --retry 3 http://localhost:7464/ping/<ping-key>

# hoặc bọc tác vụ: báo bắt đầu, rồi báo mã thoát
curl -fsS -m 10 http://localhost:7464/ping/<ping-key>/start
./backup.sh; curl -fsS -m 10 http://localhost:7464/ping/<ping-key>/$?
```

[`examples/cron-wrapper.sh`](examples/cron-wrapper.sh) làm sẵn việc này, và gửi
kèm những dòng output cuối của tác vụ.

## API ping

Mọi endpoint đều nhận `GET`, `HEAD` và `POST`. `<ping-key>` là khóa ping bí mật
của check (một UUID), hiện ở trường `ping_key` và `ping_url` trong API và trên
trang chi tiết check của dashboard. Nó không phải `id` của check: `id` dùng để
gọi tên check trong API, link dashboard và thông báo, và không ping được.

| Endpoint | Ý nghĩa |
|---|---|
| `/ping/<ping-key>` | Thành công |
| `/ping/<ping-key>/start` | Tác vụ bắt đầu (để đo thời gian chạy) |
| `/ping/<ping-key>/fail` | Tác vụ lỗi: check chuyển sang down ngay |
| `/ping/<ping-key>/log` | Chỉ lưu thông điệp, không đổi trạng thái |
| `/ping/<ping-key>/<0-255>` | Mã thoát: 0 là thành công, khác 0 là lỗi |

- **`?rid=<id>`** ghép một `start` với lần kết thúc tương ứng khi các lần chạy chồng nhau.
- **Body của request** (POST) được lưu cùng ping, cắt còn `ping_body_limit`
  (mặc định 10 KiB). Request lớn hơn 1 MiB bị từ chối.
- **Phản hồi**: `200 OK`. Khóa ping không tồn tại trả `404 not found`. Khi hàng đợi
  ghi đã đầy, ferroping trả `503` kèm `Retry-After: 1` thay vì dùng bộ nhớ vô hạn.
  Hàng đợi bị giới hạn hai lần: tối đa `writer_queue_capacity` ping, và tối đa
  `writer_queue_bytes` byte body (mặc định 64 MiB).
- **Check đang tạm dừng** sẽ chạy lại khi nhận ping kế tiếp.

### Quy tắc trạng thái

Giống Healthchecks:

- **Ping đầu tiên**: check mới chuyển sang `up` khi nhận ping thành công đầu tiên.
- **Lịch theo chu kỳ**: down khi không có ping nào trong *chu kỳ + ân hạn*.
- **Lịch cron**: down khi lần chạy dự kiến trễ quá *ân hạn*.
- **Lần chạy chưa xong**: có `start` mà quá *ân hạn* không thấy báo kết thúc thì down.
- **Khi nào được báo**: chỉ khi chuyển giữa `up` và `down`. Nhiều ping liên
  tiếp cùng trạng thái thì không báo.

**Khác Healthchecks: không có cơn bão báo DOWN giả sau khi chính ferroping gặp sự cố.**
Sau khi khởi động lại, khi ghi database thất bại, khi hàng đợi ping đầy (ping bị trả 503)
hoặc khi đồng hồ hệ thống nhảy, ferroping có thể đã bỏ lỡ những ping được gửi tới. Khi đó
nó hoãn các lần chuyển `up` → `down` mới thêm một khoảng *ân hạn* sau sự cố; một ping đến
trong khoảng đó sẽ hủy lần chuyển. Các sự cố cách nhau dưới 5 phút được gộp thành một đợt,
và việc hoãn không bao giờ kéo dài quá một khoảng ân hạn tính từ thời điểm muộn hơn giữa
hạn chót của check và lúc đợt sự cố bắt đầu, nên kể cả 503 liên tục cũng không thể chặn
cảnh báo. Đánh đổi: sau khi ferroping gặp sự cố, một sự cố thật được báo trễ tối đa một
khoảng ân hạn. Check đã `down` từ trước vẫn giữ `down` sau khi khởi động lại và không bị
báo lại.

**Lịch cron khi chuyển giờ mùa hè.** Vào ngày đồng hồ nhảy tới, một lần chạy có giờ rơi
vào khoảng bị bỏ qua (ví dụ `30 2 * * *` ở `Europe/Berlin`) được kỳ vọng lúc 03:00 giờ
địa phương, ngay sau lúc nhảy, giống cách Vixie cron và cronie chạy nó. Vào ngày đồng hồ
lùi lại, giờ lặp hai lần chỉ được tính một lần, ở lần xuất hiện đầu tiên. Nếu bộ lập
lịch trên máy chủ bỏ qua giờ không tồn tại thay vì chạy tác vụ sau lúc nhảy, ngày đó sẽ
không có ping và bạn nhận một báo DOWN giả mỗi năm. Hãy đặt ân hạn lớn hơn, hoặc tránh
lập lịch trong khoảng 02:00 đến 03:00 giờ địa phương.

### Chuyển từ Healthchecks sang

Chỉ URL ping là tương thích; REST API là thiết kế riêng của ferroping.

1. **Tạo lại từng check** bằng `POST /api/v1/checks`, truyền UUID cũ của
   Healthchecks vào `"ping_key"`, để các tác vụ giữ nguyên URL. (Form New check
   trên dashboard cũng có trường tùy chọn này.) ferroping cấp cho check một
   `id` công khai mới.
2. **Cập nhật script**: thay `https://hc-ping.com` (hoặc host Healthchecks của
   bạn) bằng `base_url` của ferroping.

## Cấu hình

Cấu hình được đọc theo thứ tự sau, cái sau ghi đè cái trước:

1. giá trị mặc định;
2. file TOML (`--config đường-dẫn` hoặc `FERROPING_CONFIG`; `ferroping init-config`
   ghi một file có đủ giá trị mặc định, hoặc xem
   [`examples/ferroping.toml`](examples/ferroping.toml));
3. biến môi trường.

Mỗi khóa bên dưới cũng là một khóa TOML, viết thường và bỏ tiền tố
(`FERROPING_LISTEN` → `listen`). Với biến môi trường, danh sách viết cách nhau
bằng dấu phẩy.

| Biến | Mặc định | Ý nghĩa |
|---|---|---|
| `FERROPING_LISTEN` | `127.0.0.1:7464` | `host:port`, hoặc `unix:/đường/dẫn.sock` |
| `FERROPING_UNIX_SOCKET_MODE` | không đặt | Quyền của file unix socket, viết hệ bát phân (`660`); không đặt thì theo umask. Chỉ dùng với địa chỉ `unix:` |
| `FERROPING_DATA_DIR` | `./data` (`/data` trong Docker) | Cơ sở dữ liệu, khóa bí mật và chứng chỉ ACME. Được đặt về chế độ 0700 khi khởi động, nên hãy dùng một thư mục riêng |
| `FERROPING_BASE_URL` | `http://127.0.0.1:7464` | URL công khai, dùng trong URL ping và link cảnh báo. Phải khớp địa chỉ bạn mở trên trình duyệt: form của dashboard (kể cả đăng nhập) bị từ chối `403` nếu origin khác |
| `FERROPING_ADMIN_PASSWORD` | chưa đặt | Mật khẩu dashboard. Không đặt thì không đăng nhập dashboard được |
| `FERROPING_API_KEY` | chưa đặt | Khóa REST API. Không đặt thì API bị tắt. Giá trị rỗng bị từ chối khi khởi động (mật khẩu và secret key cũng vậy) |
| `FERROPING_SECRET_KEY` | tự sinh | Base64, ít nhất 64 byte; dùng để mã hóa cookie phiên. Không đặt thì tự sinh vào `<data_dir>/secret.key` |
| `FERROPING_PING_BODY_LIMIT` | `10240` | Số byte của body ping được lưu |
| `FERROPING_WRITER_BATCH_MAX` | `5000` | Số sự kiện trong một transaction |
| `FERROPING_WRITER_FLUSH_MS` | `150` | Thời gian tối đa một ping chờ trước khi được ghi |
| `FERROPING_WRITER_QUEUE_CAPACITY` | `100000` | Số ping được phép chờ ghi; vượt quá thì trả `503` |
| `FERROPING_WRITER_QUEUE_BYTES` | `67108864` | Số byte body được phép chờ ghi (64 MiB); vượt quá thì trả `503`. Số byte được trả lại khi writer lấy ping ra khỏi hàng đợi, không phải khi đã lưu: trong lúc ghi cơ sở dữ liệu đang lỗi, lô đang được thử lại cũng giữ body của nó, nên bộ nhớ dành cho body có thể lên gần gấp đôi giá trị này |
| `FERROPING_PINGS_KEPT_PER_CHECK` | `100` | Số ping lịch sử giữ cho mỗi check, từ `1` đến `10000` (giá trị khác làm server không khởi động). Áp dụng ở mỗi lần gộp ping (mỗi 10 lô của writer): một check được cắt bớt khi nhận ping kế tiếp, nên giảm giá trị này không làm nhỏ lại check không còn nhận ping |
| `FERROPING_FLIPS_KEPT_PER_CHECK` | `100` | Số lần đổi trạng thái giữ cho mỗi check, từ `1` đến `10000` (giá trị khác làm server không khởi động) |
| `FERROPING_RETENTION_INTERVAL_SECS` | `300` | Bao lâu dọn một lần các lần đổi trạng thái cũ, alert đã gửi/thất bại và mục giới hạn đăng nhập (ping do writer cắt, không phải tác vụ này), từ `1` đến `604800` (7 ngày) |
| `FERROPING_SQLITE_CACHE_MB` | `16` | Bộ nhớ đệm trang SQLite của mỗi kết nối dùng chung (API, dashboard, cảnh báo, retention) |
| `FERROPING_WRITER_CACHE_MB` | `64` | Bộ nhớ đệm trang SQLite của kết nối writer; quyết định tốc độ ghi khi database đầy và có nhiều check |
| `FERROPING_TRUSTED_PROXIES` | trống | IP/CIDR được phép đặt IP client qua `X-Forwarded-For` / `Forwarded` |
| `FERROPING_TLS_CERT`, `FERROPING_TLS_KEY` | chưa đặt | File PEM: phục vụ HTTPS bằng chứng chỉ này |
| `FERROPING_ACME_DOMAINS` | trống | Lấy chứng chỉ Let's Encrypt cho các domain này |
| `FERROPING_ACME_EMAIL` | chưa đặt | Email liên hệ cho Let's Encrypt |
| `FERROPING_ACME_STAGING` | `false` | Dùng server staging của Let's Encrypt (để thử) |
| `FERROPING_HTTP_REDIRECT_LISTEN` | chưa đặt | Khi bật TLS, nghe thêm ở đây (ví dụ `0.0.0.0:80`) và chuyển hướng mọi request tới cùng đường dẫn trên host của `base_url`, khi đó `base_url` phải là `https://` (header `Host` của client không được dùng) |
| `FERROPING_MAX_CONNECTIONS` | `10000` | Số kết nối client mở cùng lúc tối đa; kết nối vượt quá sẽ chờ trong hàng đợi accept của hệ điều hành. Nên đặt thấp hơn giới hạn file descriptor của process |
| `FERROPING_METRICS_ENABLED` | `true` | Bật `/metrics` |
| `FERROPING_METRICS_TOKEN` | chưa đặt | Khi đặt, `/metrics` yêu cầu `Authorization: Bearer <token>`. Không được để trống |
| `FERROPING_LOG_FORMAT` | `pretty` | `pretty` hoặc `json` |
| `FERROPING_ALLOW_PRIVATE_TARGETS` | `false` | Cho phép gửi thông báo tới địa chỉ nội bộ (loopback, `10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `fc00::/7`, `fe80::/10`). Xem [Đích gửi webhook](#đích-gửi-webhook) |
| `FERROPING_NOTIFY_TIMEZONE` | `UTC` | Múi giờ IANA cho thời gian trong tin cảnh báo và trên dashboard (`Asia/Ho_Chi_Minh`, `Europe/Berlin`). JSON của webhook luôn dùng UTC |

Mức chi tiết của log đặt bằng `RUST_LOG` (ví dụ `RUST_LOG=ferroping=debug`).

## Triển khai

| Chế độ | Khi nào dùng | Cấu hình |
|---|---|---|
| HTTP thường | Sau proxy lo phần TLS, hoặc chạy ở máy | `FERROPING_LISTEN=127.0.0.1:7464` |
| Unix socket | Sau proxy trên cùng máy | `FERROPING_LISTEN=unix:/run/ferroping/ferroping.sock` |
| TLS từ file | Chạy độc lập, có chứng chỉ riêng | `FERROPING_TLS_CERT`, `FERROPING_TLS_KEY` |
| TLS tự động | Chạy độc lập, có domain công khai | `FERROPING_ACME_DOMAINS`, `FERROPING_ACME_EMAIL` |

- **TLS tự động** dùng challenge TLS-ALPN-01, nên Let's Encrypt phải truy cập
  được ferroping ở cổng 443. Chứng chỉ được lưu ở `<data_dir>/acme`.
- **Unix socket** do user của ferroping tạo, và proxy cần quyền ghi trên file đó
  mới kết nối được. Proxy chạy bằng root (Caddy trong image chính thức) kết nối
  được với quyền mặc định. Proxy chạy bằng user khác (nginx bằng `www-data`) cần
  một group chung và `FERROPING_UNIX_SOCKET_MODE=660`, với thư mục chứa socket
  thuộc group đó (ví dụ systemd `RuntimeDirectory=` kèm `Group=`). Qua socket,
  proxy luôn được tin cho `X-Forwarded-For`, nên nó phải tự đặt header này (Caddy
  và `proxy_set_header` của nginx đều làm).
- **Cổng dưới 1024** cần quyền `CAP_NET_BIND_SERVICE` nếu không chạy bằng root.
  Unit systemd trong `examples/` đã đặt sẵn quyền này. Với Docker, map
  `443:8443` như trong `examples/docker-compose.yml`.
- **Bản build chỉ dùng sau proxy** có thể bỏ phần TLS:
  `cargo build --release --no-default-features`.

### Ví dụ

Thư mục [`examples/`](examples/) có:

- `docker-compose.yml`: chạy độc lập với Let's Encrypt;
- `docker-compose.caddy.yml` kèm `Caddyfile`, và `nginx.conf`: chạy sau proxy;
- `docker-compose.caddy-unix.yml` kèm `Caddyfile.unix`: chạy sau Caddy qua unix
  socket (không có cổng TCP giữa hai bên; lưu nhiều hơn khoảng 19% ping/s trên một CPU);
- `ferroping.service`: unit systemd đã được siết bảo mật, sẵn sàng cho nginx qua unix
  socket (`Group=www-data`, mọi thứ trừ socket đều riêng tư);
- `ferroping.toml`: đủ mọi key kèm giải thích, cấu hình cho server chạy sau proxy;
- `ferroping.env.example`: các giá trị bí mật dưới dạng file env để điền vào.

**Danh sách kiểm tra cho unix socket.** Ai kết nối được vào socket thì được tin
khi đặt `X-Forwarded-For`, nên chỉ proxy được phép chạm tới nó:

- quyền `660` với một group chỉ gồm ferroping và proxy, hoặc quyền mặc định khi
  proxy chạy bằng root; không bao giờ dùng `666` hay `777`;
- socket nằm trong thư mục riêng (`/run/ferroping`, quyền `750`), không đặt trong `/tmp`;
- umask chặt (`UMask=0077` trong systemd);
- proxy ghi đè `X-Forwarded-For` bằng địa chỉ nó thấy (Caddy tự làm; nginx:
  `proxy_set_header X-Forwarded-For $remote_addr`);
- với Docker, volume chứa socket chỉ mount vào ferroping và proxy.

Các file Compose đọc mật khẩu admin (và, với `docker-compose.yml`, cả API key) từ
shell hoặc từ file `.env` nằm cạnh chúng, và không chịu khởi động nếu thiếu:
`FERROPING_ADMIN_PASSWORD=... FERROPING_API_KEY=... docker compose up -d`, hoặc
`cp ferroping.env.example .env`, điền giá trị rồi `docker compose up -d`.

### Endpoint sức khỏe

| Endpoint | Ý nghĩa | Dùng cho |
|---|---|---|
| `/livez` | Tiến trình đang chạy và phục vụ HTTP. Không đụng đến database. | Khởi động lại (liveness) |
| `/readyz` | Sẵn sàng nhận traffic: database trả lời và writer đang chạy, đang lưu ping. Ngược lại trả `503`. Các dòng check không đọc được lúc khởi động không làm instance mất trạng thái sẵn sàng (nếu không sẽ không còn ping nào được định tuyến tới); chúng được báo qua metric `ferroping_checks_unreadable` và log khởi động. `/healthz` là tên khác của endpoint này. | Load balancer (readiness) |

Các endpoint này không cần xác thực và nội dung trả về không để lộ gì nhạy cảm.

**Đừng khởi động lại khi `/readyz` lỗi vì đầy đĩa.** Ping đang nằm trong bộ nhớ
trong lúc writer thử lại; khởi động lại sẽ làm mất chúng. Hãy giải phóng đĩa,
ferroping sẽ tự phục hồi.

`ferroping healthcheck [--url <http-url>]` kiểm tra một server đang chạy và thoát
với mã `0` hoặc `1`. Image Docker dùng nó làm `HEALTHCHECK` (image không có
`curl`). Nó đọc cùng cấu hình với `serve` (`listen`, từ TOML và `FERROPING_*`) và
không bao giờ mở database:

- TCP thường: `GET /livez` (địa chỉ không xác định như `0.0.0.0` được kiểm tra
  qua loopback);
- unix socket: `GET /livez` qua socket;
- TLS (file hoặc ACME): chỉ kết nối TCP tới cổng TLS, không bắt tay TLS. Việc này
  cho thấy tiến trình vẫn nhận kết nối, đủ cho liveness.

`--url` đổi đích kiểm tra và chỉ nhận `http://`. Probe bỏ cuộc sau 3 giây. Các
image cũng đặt sẵn `FERROPING_LOG_FORMAT=json`.

### Chạy sau reverse proxy

- **Đặt `FERROPING_BASE_URL`** là URL `https://` công khai. Cookie phiên sẽ
  được đánh dấu `Secure` khi URL này là https.
- **Đặt `FERROPING_TRUSTED_PROXIES`** là địa chỉ của proxy, để IP client được
  lưu là IP thật và không bị giả mạo. Việc này cũng liên quan đến bảo mật: sau
  10 lần nhập sai mật khẩu dashboard hoặc API key trong 15 phút, IP đó bị khóa 15
  phút (HTTP 429, kể cả khi gửi đúng bí mật). Nếu không đặt `trusted_proxies`,
  mọi client dùng chung IP của proxy, nên một kẻ tấn công có thể khóa tất cả mọi
  người. Qua Unix socket, proxy cũng phải gửi `X-Forwarded-For`, nếu không mọi client
  dùng chung một bucket. `/ping/` không bị giới hạn kiểu này.
- **Tắt hoặc lọc access log của proxy cho `/ping/`.** Khóa ping trong URL ping
  là bí mật: ai có nó đều gửi ping được. ferroping che khóa ping trong log của
  mình, nhưng proxy thì ghi lại đầy đủ mọi URL. `examples/nginx.conf` có sẵn
  `access_log off` cho đường dẫn này.
- **Khóa ping có thể đẩy lịch sử ping ra ngoài.** Ai có khóa ping của một check đều có thể
  gửi đủ ping để thay thế `pings_kept_per_check` ping mới nhất của nó trong vài giây (ping
  cũ hơn bị cắt ở lần gộp kế tiếp). Lịch sử đổi trạng thái và alert đã gửi không bị ảnh
  hưởng. Hãy coi URL ping là bí mật; ferroping chưa có giới hạn tốc độ theo từng check.

## REST API

Mọi endpoint nằm dưới `/api/v1` (xem [Phiên bản API](#phiên-bản-api)). Xác thực bằng `Authorization: Bearer <api_key>`
hoặc `X-Api-Key: <api_key>`. Dữ liệu vào và ra đều là JSON. Lỗi có dạng
`{"error": "...", "code": "..."}`.

| Phương thức và đường dẫn | Tác dụng |
|---|---|
| `GET /checks`, `POST /checks` | Liệt kê, tạo mới |
| `GET`, `PATCH`, `DELETE /checks/{id}` | Xem, sửa, xóa |
| `POST /checks/{id}/pause` | Tạm dừng đến ping kế tiếp |
| `GET /checks/{id}/pings`, `GET /checks/{id}/flips` | Lịch sử ping, các lần đổi trạng thái |
| `GET /channels`, `POST /channels` | Liệt kê, tạo mới |
| `GET`, `PATCH`, `DELETE /channels/{id}` | Xem, sửa, xóa |
| `POST /channels/{id}/test` | Gửi tin nhắn thử |

`GET /checks` trả về từng trang, sắp theo tên. Phản hồi có dạng
`{"checks": [...], "next": "<cursor>"}`; gửi lại `next` qua `?after=` để lấy trang
sau, cho đến khi `next` là `null`. Cursor là chuỗi mờ, đừng tự tạo. Các tham số
khác: `limit` (mặc định 100, tối đa 500), `status` (`new`, `up`, `down`, `paused`)
và `tag` (khớp đúng một tag). `after` hoặc `status` sai định dạng bị trả
`400 invalid_input`.

```sh
curl -X POST http://localhost:7464/api/v1/checks \
  -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"name": "nightly-backup", "schedule": {"kind": "cron", "cron": "0 3 * * *", "tz": "Asia/Ho_Chi_Minh"}, "grace_secs": 1800}'
```

Phản hồi có `id` công khai của check (do server chọn; gửi `id` lên sẽ bị `400`),
`ping_key` bí mật và `ping_url`. Lịch theo chu kỳ có dạng
`{"kind": "period", "period_secs": 3600}`. `period_secs` và `grace_secs` đều phải từ 60
đến 31536000 (một năm), giống Healthchecks; giá trị khác bị trả `400`. Các trường tùy chọn:

- `ping_key`: giữ UUID của một URL ping có sẵn (mặc định: một UUID ngẫu nhiên
  mới). Nó không được trùng `ping_key` hoặc `id` của check khác, nếu không sẽ trả
  `409 conflict`;
- `description`, `tags`;
- `channels`: danh sách id kênh cần báo.

## Thông báo

Tạo kênh trong dashboard (**Channels → New**) hoặc bằng `POST /api/v1/channels`,
với `kind` và `config` theo bảng dưới. Sau đó gắn kênh vào các check và bấm **Test**.

| `kind` | `config` |
|---|---|
| `telegram` | `{"bot_token": "123:ABC…", "chat_id": "-100123…"}`, có thể thêm `"message_thread_id": 42`. Xem [Telegram](#telegram) |
| `slack` | `{"webhook_url": "https://hooks.slack.com/services/…"}` (incoming webhook) |
| `discord` | `{"webhook_url": "https://discord.com/api/webhooks/…"}` |
| `webhook` | `{"url": "https://example.com/hook"}`: nhận một POST JSON |

Mỗi cảnh báo gồm tên check, trạng thái mới, thời điểm ping cuối và link tới
dashboard. Khi một ping `fail` hoặc exit code khác 0 làm check chuyển sang down, cảnh
báo còn hiện nội dung tác vụ đã gửi: phần cuối của body ping, tối đa 500 ký tự (hãy
gửi vài dòng cuối của tác vụ, ví dụ `tail -n 20 job.log | curl --data-binary @- …/fail`).
Thời gian hiển thị theo `notify_timezone` (`FERROPING_NOTIFY_TIMEZONE`, mặc định UTC).
Cách gửi cảnh báo:

- **Ít nhất một lần.** Cảnh báo chỉ được đánh dấu đã gửi sau khi endpoint nhận
  nó. Nếu ferroping dừng (hoặc request hết thời gian chờ) sau khi endpoint đã
  nhận nhưng trước khi việc đó được ghi lại, cảnh báo sẽ được gửi lại. JSON
  webhook v1 không có id sự kiện; bên nhận không được xử lý hai lần có thể lọc
  trùng theo `check_id`, `status` và `at`.
- **Thử lại trong khoảng một ngày.** Gửi lỗi thì được thử lại với backoff tăng
  dần (10 s, 30 s, 90 s, … rồi mỗi giờ một lần), trong khoảng một ngày (30
  lần). Sau đó cảnh báo được tính là thất bại trong log và trong `/metrics`.
  Cảnh báo xếp hàng trong lúc chính ferroping ngừng chạy hơn khoảng một ngày
  vẫn được thử gửi một lần trước khi bị bỏ.
- **Tôn trọng giới hạn tốc độ.** Khi một kênh trả `429 Too Many Requests`,
  ferroping chờ đúng thời gian trong `Retry-After` (tối đa một giờ; đọc cả
  `retry_after` của Telegram) và lần chờ này không tính vào số lần thử. Cảnh
  báo vẫn bị giới hạn sau khoảng một ngày thì bị bỏ.
- **Down trước Up.** Với mỗi check và kênh, cảnh báo được gửi theo thứ tự: Up
  không bao giờ được gửi trước Down mà nó kết thúc, kể cả khi Down đó đang chờ
  thử lại.
- **Mỗi kênh gửi từng cái một.** Cảnh báo tới cùng một kênh được gửi lần lượt,
  để một loạt cảnh báo dồn dập không chạm giới hạn tốc độ của kênh. Các kênh
  khác nhau được gửi song song, và một kênh hỏng hay chậm không làm chậm các
  kênh còn lại.

### Telegram

1. Tạo bot bằng @BotFather (`/newbot`); bạn nhận được **bot token**.
2. Thêm bot vào nhóm, hoặc đặt bot làm admin của kênh. Với chat riêng, hãy nhắn
   cho bot một tin trước.
3. Tìm **chat id**: sau khi có một tin trong chat đó, mở
   `https://api.telegram.org/bot<token>/getUpdates` và đọc `chat.id` (nhóm và kênh
   bắt đầu bằng `-100`). Kênh công khai cũng có thể ghi là `"@ten_kenh"`.
4. **Để gửi vào một topic của nhóm có Topics**, thêm `"message_thread_id"`. Đó là
   số đứng trước số thứ tự tin nhắn trong link tin nhắn: với
   `https://t.me/c/1234567890/42/100` thì topic là `42`. Tạo mỗi topic một channel
   và gắn từng check vào channel của topic tương ứng. Không có trường này, tin sẽ
   vào topic General.

Tin nhắn dùng định dạng HTML của Telegram (tên check in đậm, có link tới dashboard).
Tin hồi phục (Up) đến không kèm âm báo; tin Down và tin test vẫn báo như thường.

### Bí mật trong config của channel

Bot token và URL webhook cho phép gửi tin vào kênh, nên API và dashboard không bao
giờ hiện lại chúng:

| kind | hiển thị |
|---|---|
| `telegram` | `"bot_token": "123456:***"` (id của bot, phần bí mật bị ẩn) |
| `slack`, `discord` | phần cuối URL (khóa) thành `***`; `?thread_id=` của Discord được giữ |
| `webhook` | giá trị query và mật khẩu thành `***`; host và path vẫn hiện, nên hãy đặt bí mật của webhook trong query (`?token=…`) |

Để sửa các trường khác, gửi lại config đúng như được hiển thị, hoặc bỏ trường bí
mật (hay để trống): giá trị đã lưu được giữ nguyên. Trang **Edit** trên dashboard
cũng vậy: để trống ô bí mật để giữ giá trị cũ. Config còn chứa `***` sẽ bị từ chối.
Các bí mật được lưu dạng văn bản thường trong file cơ sở dữ liệu, nên hãy bảo vệ
file đó và các bản sao lưu như một file mật khẩu.

Webhook Discord có thể gửi vào một thread: thêm `?thread_id=<id>` vào cuối URL.

### Đích gửi webhook

Ai tạo được kênh thì chọn được nơi ferroping gửi request tới, nên địa chỉ đích
được kiểm tra (chống SSRF). Địa chỉ metadata của cloud (`169.254.0.0/16`,
`fd00:ec2::254`), `0.0.0.0`/`::`, multicast và broadcast không bao giờ được
phép. Địa chỉ nội bộ (loopback, `10/8`, `172.16/12`, `192.168/16`,
`100.64/10`, `192.0.0/24`, `198.18/15`, `240/4`, `fc00::/7`, `fe80::/10`,
`fec0::/10`) bị từ chối trừ khi đặt
`allow_private_targets = true` (`FERROPING_ALLOW_PRIVATE_TARGETS`), ví dụ khi
nơi nhận webhook chạy trong cùng mạng nội bộ. Địa chỉ IPv6 chứa một địa chỉ
IPv4 bên trong (`::ffff:…`, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`) được xét
như chính địa chỉ IPv4 đó. Việc kiểm tra áp dụng cho các
địa chỉ mà tên miền phân giải ra ngay lúc gửi, và cho mỗi lần chuyển hướng
(theo tối đa 3 lần). Biến môi trường proxy không được dùng khi gửi thông báo.
Khi đích trả lỗi, chỉ mã trạng thái HTTP được hiển thị và ghi log, không bao
giờ là nội dung phản hồi.

Kênh `webhook` nhận JSON dưới đây (`event` là `"test"` khi bấm nút **Test**):

```json
{
  "version": 1,
  "event": "flip",
  "check_id": "…",
  "check_name": "nightly-backup",
  "status": "down",
  "previous_status": "up",
  "at": "2026-12-02T03:40:00Z",
  "last_ping_at": "2026-12-01T03:02:11Z",
  "reason": "deadline missed",
  "detail": null,
  "url": "https://ping.example.com/checks/…",
  "text": "…"
}
```

## Phiên bản API

Mọi hợp đồng mà chương trình khác phụ thuộc vào đều có phiên bản:

| Hợp đồng | Phiên bản | Ở đâu |
|---|---|---|
| REST API | `v1` | trong URL: `/api/v1/…` |
| Payload webhook | `1` | trường `"version"` |
| Ping API | không có | `/ping/…` theo đúng URL của Healthchecks, để client sẵn có vẫn chạy |

`/livez`, `/readyz`, `/healthz`, `/metrics` và các trang dashboard không phải API có phiên bản.

Trong cùng một phiên bản, chỉ có thay đổi kiểu thêm vào: endpoint mới, trường
request tùy chọn mới, trường response mới. Client phải bỏ qua các trường
response mà nó không biết. Thay đổi phá vỡ tương thích (xóa hoặc đổi tên trường,
đổi kiểu hoặc ý nghĩa, biến trường tùy chọn thành bắt buộc) sẽ thành phiên bản
mới, `/api/v2` hoặc `"version": 2`, chạy song song với bản cũ. Bản cũ được giữ
ít nhất thêm một bản phát hành minor; việc ngừng hỗ trợ được báo trong
`CHANGELOG.md`, và từ đó response của nó có header `Deprecation` và `Sunset`.

Phiên bản API tách biệt với phiên bản phát hành (`0.1.0`, …): một bản phát hành
mới vẫn có thể phục vụ `/api/v1` không đổi.

## Đánh đổi về độ bền dữ liệu

Ping được nhận là áp dụng vào bộ nhớ ngay: trạng thái, hạn chót và cảnh báo
được quyết định tức thì. Việc ghi vào SQLite diễn ra ngay sau đó, theo từng lô.
Đó là lý do ferroping nhanh, và cũng quyết định những gì có thể mất khi bị sập:

- **Đã nhận nhưng chưa ghi.** Bình thường tối đa là một lô (150 ms). Khi tải
  rất cao, ping có thể chờ lâu hơn trong hàng đợi ghi: tối đa
  `writer_queue_capacity` sự kiện (100.000, tức vài giây ở tốc độ tối đa). Nếu
  tiến trình chết (`kill -9`, lỗi, mất điện), hàng đợi đó mất theo: các ping đó,
  và các lần đổi trạng thái nằm trong đó. Sau khi khởi động lại, các hạn bị lỡ
  được phát hiện lại từ cơ sở dữ liệu, nên một tác vụ *không chạy* vẫn được báo.
  Ping `fail` còn nằm trong hàng đợi là cảnh báo duy nhất có thể bị mất.
- **Đã ghi.**
  - Lần đổi trạng thái và các cảnh báo của nó được lưu trong cùng một
    transaction và được đẩy hẳn xuống đĩa (`synchronous = FULL`), nên vẫn còn
    sau khi mất điện. Cảnh báo chưa gửi sẽ được gửi sau khi khởi động lại.
  - Lịch sử ping được commit mà không đẩy xuống đĩa ngay. Nó vẫn còn khi tiến
    trình bị sập, nhưng nếu mất điện hoặc hệ điều hành sập thì vài lô cuối có
    thể bị mất.
- **Đĩa lỗi.** Nếu SQLite không ghi được, ferroping giữ lại lô và thử lại. Ping
  nhận `503` và `/readyz` báo lỗi cho đến khi đĩa hoạt động lại.

## Sao lưu và khôi phục

```sh
ferroping backup /backups/ferroping-$(date +%F).db
```

Lệnh này ghi một bản sao nhất quán của database bằng `VACUUM INTO` của SQLite. Chạy
được khi server đang hoạt động, không bao giờ chạy migration, từ chối DEST đã tồn tại
và tạo DEST với quyền 0600 (trong đó có ping key bí mật). Hãy sao chép cả
`<data_dir>/secret.key` và `<data_dir>/acme/`. Để khôi phục: dừng ferroping, thay
`ferroping.db`, xóa mọi `ferroping.db-wal` và `ferroping.db-shm` cũ (với snapshot thô của
volume thì khôi phục `.db` cùng `-wal` và `-shm` từ cùng một snapshot), rồi khởi động lại.
Nên dùng `ferroping backup` thay vì sao chép thô. Có thể
dùng Litestream để sao lưu liên tục. Chi tiết và sổ tay xử lý sự cố (tiếng Anh):
[`docs/operations.md`](docs/operations.md).

## Danh sách kiểm tra bảo mật

Trước khi đưa ferroping ra ngoài, hãy đi qua danh sách này. Lý do của từng mục có
trong [`SECURITY.md`](SECURITY.md) và các mục được dẫn link bên dưới.

**Bí mật và quyền truy cập**

- [ ] `FERROPING_ADMIN_PASSWORD` và `FERROPING_API_KEY` là chuỗi ngẫu nhiên dài
      (`ferroping init-config` sinh sẵn), để trong file env hoặc kho bí mật với
      quyền 0600, không để trong `ferroping.toml` hay trong git.
- [ ] Đã đặt `FERROPING_METRICS_TOKEN` nếu người khác truy cập được `/metrics`.
- [ ] `FERROPING_BASE_URL` đúng địa chỉ `https://` bạn mở dashboard: nó là lớp chặn
      CSRF và làm cookie phiên được đánh dấu `Secure`.
- [ ] URL ping được coi là bí mật: ai có URL là gửi được ping cho check đó.

**Mạng**

- [ ] Người dùng chỉ vào ferroping qua HTTPS: TLS tự động, TLS từ file, hoặc
      reverse proxy ([Triển khai](#triển-khai)).
- [ ] Khi không có proxy phía trước, `FERROPING_LISTEN` chỉ mở đúng chỗ cần mở
      (mặc định là `127.0.0.1`).
- [ ] Khi chạy sau proxy, `FERROPING_TRUSTED_PROXIES` liệt kê đúng địa chỉ của
      proxy, để cơ chế khóa đăng nhập đếm theo IP thật của client
      ([Chạy sau reverse proxy](#chạy-sau-reverse-proxy)).
- [ ] Access log của proxy cho `/ping/` đã tắt hoặc được lọc (nếu không nó ghi lại
      mọi ping key).
- [ ] `FERROPING_ALLOW_PRIVATE_TARGETS` vẫn tắt, trừ khi một webhook nhận tin phải
      nằm trong mạng nội bộ ([Đích gửi webhook](#đích-gửi-webhook)).

**Dữ liệu lưu trên đĩa**

Cơ sở dữ liệu chứa ping key cùng bot token và URL webhook của các channel dưới dạng
văn bản thường. ferroping tạo thư mục dữ liệu với quyền 0700, file cơ sở dữ liệu và
file backup với quyền 0600, nên chỉ user của nó (và root) đọc được.

- [ ] Thư mục dữ liệu (volume Docker) chỉ user của ferroping đọc được. Với Docker,
      ai trong group `docker` cũng đọc được mọi volume: hãy coi group đó như root.
- [ ] Backup được mã hóa trước khi rời máy chủ (`age`, `gpg`, hoặc công cụ backup
      tự mã hóa như restic, borg), và có kèm `<data_dir>/secret.key`:
      ```sh
      ferroping backup /tmp/fp.db && age -r <public-key> -o fp.db.age /tmp/fp.db && rm /tmp/fp.db
      ```
- [ ] Ổ đĩa (hoặc volume cloud và các snapshot của nó) được mã hóa.

**Cập nhật**

- [ ] Bạn chạy bản phát hành mới nhất (trước 1.0 chỉ bản mới nhất được vá bảo
      mật), và theo dõi mục release của repo để biết các cảnh báo bảo mật.

**Khi một bí mật bị lộ**

- **Mật khẩu admin hoặc API key:** đổi giá trị mới rồi khởi động lại ferroping. Đổi
  mật khẩu admin cũng đăng xuất mọi phiên dashboard.
- **Bot token hoặc URL webhook:** thu hồi ở phía nhà cung cấp (Telegram: `/revoke`
  với @BotFather; Slack và Discord: xóa webhook rồi tạo cái mới), rồi cập nhật
  channel.
- **Ping key:** tạo check mới với key mới và cập nhật tác vụ gửi ping.
- **Cơ sở dữ liệu hoặc một bản backup:** làm tất cả các bước trên cho mọi channel
  và check trong đó.

## Dung lượng

- **RAM** ≈ 600 B mỗi check + `writer_cache_mb` + `sqlite_cache_mb` × 8 kết nối + `writer_queue_bytes`.
- **Đĩa**, trường hợp tệ nhất: `pings_kept_per_check` × `ping_body_limit` × số check, cộng thêm index.

Cách tính nằm ở [`docs/operations.md`](docs/operations.md#capacity).

## Nâng cấp

**Cài bằng bộ cài (deploy kit):** chạy `./update.sh` trong thư mục cài. Bản vá chỉ cần
image mới (file Compose dùng tag minor, như `0.5`). Với bản minor mới, script tải bộ cài
mới, kiểm tra checksum (và attestation của bản build, nếu `gh` đã đăng nhập) và hỏi, rồi sao lưu database, đổi tag image, khởi động lại và chờ
health check (xem [`deploy/README.md`](deploy/README.md#update)).

Migration chạy khi khởi động. Hãy sao lưu trước (`ferroping backup`). Không hỗ trợ quay
lại bản cũ sau khi đã có migration mới: hãy khôi phục bản sao lưu trước khi nâng cấp
và chạy bản cũ. Xem [`docs/operations.md`](docs/operations.md#upgrading-and-rolling-back).

Migration `0002` (lưu trữ ping) ghi lại các bảng ping. Nó cần dung lượng đĩa trống khoảng
gấp đôi kích thước cơ sở dữ liệu (các bảng mới cộng với WAL) và khoảng 0,5 GB RAM (đo trên
cơ sở dữ liệu 1,2 GB với 2 triệu ping), và với cơ sở dữ liệu lớn có thể mất vài phút. Sau
đó file vẫn lớn hơn khoảng chừng ấy: SQLite dùng lại các trang đã giải phóng nhưng không
bao giờ thu nhỏ file. Để có file gọn, `ferroping backup` ghi một bản sao đã nén gọn
(`VACUUM INTO`); hãy dừng server và khôi phục từ bản sao đó. Trong lúc migration chạy,
server không trả lời `/livez`; log cho biết migration bắt đầu và kết thúc lúc nào. Health
check của Docker image chờ 10 phút (`--start-period=10m`). Trên Kubernetes, hãy cho lần
khởi động đầu đủ thời gian (startup probe) hoặc nới lỏng probe cho lần nâng cấp này.

**Từ v0.1 lên v0.2**, ngoài migration ở trên:

- **Cổng mặc định giờ là 7464**, không còn là 8000. Nếu bạn đang dựa vào mặc định
  (map `-p 8000:8000`, proxy trỏ vào `:8000`, để `base_url` mặc định), hoặc đặt
  `FERROPING_LISTEN` (`0.0.0.0:8000` trong Docker, `127.0.0.1:8000` với binary) và
  `FERROPING_BASE_URL` để giữ cổng 8000, hoặc chuyển map cổng và proxy sang 7464
  (`-p 8000:7464` giữ nguyên cổng bên ngoài).
- `pings_kept_per_check` và `flips_kept_per_check` phải nằm trong khoảng 1 đến 10000,
  `retention_interval_secs` trong khoảng 1 đến 604800; giá trị khác làm server không
  khởi động. Kiểm tra cấu hình bằng `ferroping check-config` trước khi chuyển.

**Từ v0.2 lên v0.3** (không có migration):

- **API không còn trả về bí mật của channel.** `GET /api/v1/channels` hiện bot token
  Telegram dạng `123456:***`, khóa trong URL webhook Slack hay Discord dạng `***`, và
  giá trị query cùng mật khẩu trong URL webhook dạng `***`. Script nào đọc các giá trị
  này từ API phải tự giữ bản sao của mình. Gửi lại config của channel nguyên trạng
  (hoặc không có trường bí mật) thì bí mật đã lưu được giữ nguyên.
- **Tin Telegram dùng định dạng HTML**, và tin hồi phục (Up) đến không kèm âm báo.
  Không cần cấu hình gì; bot nào đọc tin của ferroping cần chờ nội dung mới.

**Từ v0.3 lên v0.4:** migration `0003` thêm một cột (`flips.detail`); nó chạy tức
thì và không ghi lại dữ liệu nào. Như mọi migration, sau đó bản v0.3 sẽ không khởi
động được trên cơ sở dữ liệu này, nên hãy sao lưu trước nếu có thể muốn quay lại.
Thời gian trong tin cảnh báo vẫn theo UTC như trước, trừ khi bạn đặt `notify_timezone`.

## Hiệu năng

Đo ngày 2026-12-04 trong container Docker giới hạn **1 CPU** (máy ảo 2 CPU trên một
laptop), với cấu hình mặc định (mỗi check giữ 100 ping, `writer_cache_mb` = 64,
`sqlite_cache_mb` = 16). Cách đo, số liệu thô và mọi thử nghiệm:
[`bench/RESULTS.md`](bench/RESULTS.md).

| Kịch bản | Ping lưu/s | Độ trễ p99 |
|---|---|---|
| 100.000 check được ping lần lượt, gửi đều 20.000/s | **20.000** (tất cả) | 3,3 ms |
| 100.000 check, quá tải: mức tối đa giữ được | **~21.000** | 3,4 ms |
| 10.000 check, lịch sử đầy, retention đang chạy, quá tải (10 phút) | **31.200** | 4,1 ms |
| TLS (file chứng chỉ), 100.000 check, quá tải ¹ | **~14.600** | 4,4 ms |
| Sau Caddy chạy trên cùng CPU, 100.000 check, quá tải ¹ | **~7.800** | 21,6 ms |
| Sau Caddy chạy trên cùng CPU, qua Unix socket, quá tải ¹ | **~9.400** | 17,7 ms |
| Sau nginx chạy trên cùng CPU (HTTP thường tới nginx), quá tải ¹ | **~10.300** | 5,8 ms |
| Sau nginx chạy trên cùng CPU, qua Unix socket, quá tải ¹ | **~11.800** | 5,1 ms |
| 100.000 check, database đầy (10,6 triệu ping, 583 MB), quá tải ² | **~12.250** | 4,0 ms |

¹ Đo ngày 2026-12-05, một ngày máy chậm hơn trên cùng máy: trong cùng các lần chạy đó
HTTP thường lưu được khoảng 14.600/s, nên TLS gần như không tốn thêm. Khi chạy sau
Caddy, Caddy dùng phần lớn CPU chung (ferroping khoảng 42%); qua Unix socket thay vì
TCP thì cả hai tốn ít hơn khoảng 14% CPU cho mỗi request. nginx tốn ít CPU hơn Caddy
nhiều (khoảng 9 MiB bộ nhớ so với 55), nên khi chạy sau nginx, ferroping lại là nút thắt.

² Đo ngày 2026-12-05. Database đầy thì chậm hơn vì mỗi lần merge chạm tới các trang
nằm khắp file; page cache 64 MiB của writer (`writer_cache_mb`) giữ được phần lớn số
trang đó, còn với 16 MiB thì chỉ lưu được khoảng 9.600/s.

- **Cảnh báo:** thay đổi trạng thái đọc được qua API trong vòng 251 ms (p99) khi
  nhận 10.000 ping/s. Khi quá tải, thời gian chờ lâu nhất từ lúc đổi trạng thái đến
  lúc commit là 3,8 s.
- **Đọc lịch sử:** `GET /api/v1/checks/{id}/pings?limit=100` trả lời trong 12,4 ms
  (p99), và 5,9 ms khi mỗi check giữ 10.000 ping.
- **Bộ nhớ:** 96 MiB với 10.000 check khi có tải, khoảng 130 MiB với 100.000 check,
  và khoảng 195 MiB với 100.000 check khi database đầy (cache của writer đã đầy).
- **Ổ đĩa:** giữ 100 ping mỗi check thì 10.000 check chiếm khoảng 65 MB.

## Lộ trình

Những thứ sau chưa có trong ferroping và là ứng viên cho các phiên bản sau:

- nhiều người dùng, nhóm và phân quyền;
- kênh email, Zalo, PagerDuty và SMS;
- gửi số liệu kèm ping, quy tắc ngưỡng, phát hiện thời gian chạy bất thường;
- nhóm check, chủ động kiểm tra khi lỡ ping;
- lưu trữ ngoài SQLite, chạy dự phòng (high availability);
- ping qua email, URL ping theo slug, trang trạng thái và badge.

## Đóng góp

Xem [CONTRIBUTING.md](CONTRIBUTING.md). [docs/architecture.md](docs/architecture.md)
giải thích cách các phần ghép với nhau. Code có chú thích dành cho người đang
học Rust: mỗi module mở đầu bằng ghi chú về các khái niệm Rust mà nó minh họa.

## Giấy phép

Phát hành theo [Apache License 2.0](LICENSE-APACHE) hoặc
[giấy phép MIT](LICENSE-MIT), tùy bạn chọn.
