/*
 * veil.h - veil API サーバ基盤ライブラリの C API (F-193)
 *
 * C のコールバックを HTTP ハンドラとして登録し、veil_run() で HTTP/1.1・HTTP/2 (h2c / TLS)・
 * HTTP/3 のサーバを起動する。libveil.so / libveil.a とリンクする。
 *
 * スレッドモデル:
 *   - 既定ではコールバックはハンドラ用プールのスレッドで実行される (複数スレッドから同時に呼ばれる)。
 *   - VEIL_ROUTE_INLINE を付けたルートはワーカースレッド上で実行される (ブロックしてはならない)。
 *   - user_data は複数スレッドから同時に使われても安全でなければならない。
 */
#ifndef VEIL_H
#define VEIL_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ---- エラーコード ---- */
#define VEIL_OK              0
#define VEIL_ERR_INVALID_ARG (-1) /* 引数が NULL・不正 */
#define VEIL_ERR_CONFIG      (-2) /* 設定の読み込み・上書きの失敗 */
#define VEIL_ERR_RUNTIME     (-3) /* 起動・実行時のエラー */
#define VEIL_ERR_UTF8        (-4) /* 文字列が UTF-8 ではない */
#define VEIL_ERR_CLOSED      (-5) /* 相手が切断した・ストリームが閉じている (F-210) */
#define VEIL_ERR_STATE       (-6) /* 呼べない状態 (INLINE でのストリーミング・単項の 2 回目の送信等) */
#define VEIL_ERR_FORM        (-7) /* フォームの本文が壊れている (400 を返す。F-266) */
#define VEIL_ERR_TOO_LARGE   (-8) /* フォームの本文が [api] multipart_* の上限を超えた (413 を返す。F-266) */
#define VEIL_ERR_CLIENT      (-9)  /* an outgoing call failed (URL, connection, TLS, protocol, response too large) */
#define VEIL_ERR_TIMEOUT     (-10) /* an outgoing call timed out */

/* ---- ルートのフラグ ---- */
/* コールバックをワーカースレッド上で直接実行する (既定はハンドラ用プール)。 */
#define VEIL_ROUTE_INLINE 1u
/* 要求本文を溜めずにコールバックを呼ぶ (veil_request_body_read で順に読む。INLINE とは併用不可)。 */
#define VEIL_ROUTE_STREAM_BODY 2u
/*
 * コールバックの前に本文を読み、multipart/form-data はパートに分ける (F-266。STREAM_BODY とは併用不可)。
 * [api] multipart_spool_threshold を超えるファイルは名前の無い一時ファイル ([api] upload_tmp_dir) に書き、
 * veil_multipart_next の fd で渡す (本文全体をメモリに溜めない)。壊れた本文は 400、上限超えは 413 を
 * コールバックの前に返す。
 */
#define VEIL_ROUTE_FORM 4u
/* このルートの応答を [route.compression] / [api] compression で圧縮しない (F-270)。 */
#define VEIL_ROUTE_NO_COMPRESS 8u

/* ---- 不透明型 ---- */
typedef struct veil_config   veil_config_t;   /* 設定 + 登録待ちルート */
typedef struct veil_request  veil_request_t;  /* コールバックの間だけ有効 */
typedef struct veil_response veil_response_t; /* コールバックの間だけ有効 */

/*
 * ハンドラ。0 を返すと resp を送る。非 0 なら 500。
 * resp の既定は 200・空本文。
 */
typedef int (*veil_handler_fn)(const veil_request_t *req, veil_response_t *resp, void *user_data);

/* ---- 設定 ---- */

/* ライブラリ既定の設定を作る。veil_run か veil_config_free で解放する。 */
veil_config_t *veil_config_new(void);

/* config.toml を取り込んだ設定を作る。失敗したら NULL (veil_last_error に理由)。 */
veil_config_t *veil_config_from_file(const char *path);

/*
 * 任意のキーを上書きする。path は "server.threads" のようなドット区切り、
 * toml_value は TOML の値 (文字列は引用符込み: "\"warn\"")。
 */
int veil_config_set(veil_config_t *cfg, const char *path, const char *toml_value);

/* 平文の待ち受けアドレス ([server].listen_cleartext、HTTP/1.1 + h2c)。例: "127.0.0.1:8080" (既定。外部に公開するときは "0.0.0.0:8080") */
int veil_config_listen_cleartext(veil_config_t *cfg, const char *addr);

/* TLS の待ち受けアドレス ([server].listen、HTTP/1.1 + h2 ALPN)。veil_config_tls と併用する。 */
int veil_config_listen(veil_config_t *cfg, const char *addr);

/* TLS の証明書と秘密鍵 ([tls].cert_path / key_path)。 */
int veil_config_tls(veil_config_t *cfg, const char *cert_path, const char *key_path);

/* ワーカースレッド数 ([server].threads)。 */
int veil_config_threads(veil_config_t *cfg, uint32_t n);

/*
 * 待ち受け 1 個 ([[listener]]、F-260)。veil_config_add_listener に渡す。
 * 0 で埋めたものが既定 (`veil_listener_t l = { .listen = "0.0.0.0:8080" };` は平文の HTTP/1.1 + h2c)。
 * 文字列は NULL なら省略。http2・allow_http・allow_h2c・secure_redirect は 3 値:
 * VEIL_DEFAULT (0) = 省略 (既定)、VEIL_ON (正) = true、VEIL_OFF (負) = false。threads は 0 なら省略。
 * size は sizeof(veil_listener_t) (VEIL_LISTENER_INIT が入れる)。0 はこの版 (0.10) の大きさとして読む。
 * 後の版でフィールドを末尾に足しても、古いヘッダでビルドした呼び出しは size までしか読まれない。
 */
#define VEIL_DEFAULT 0
#define VEIL_ON      1
#define VEIL_OFF     (-1)
typedef struct {
    size_t size;                         /* sizeof(veil_listener_t)、または 0 */
    const char *name;                    /* ログ・redirect_to の名前 (NULL = "listener-<添字>") */
    const char *listen;                  /* 必須。"host:port" か "unix:<path>" */
    int tls;                             /* 0 = 平文 (HTTP/1.1 + h2c)、非 0 = TLS (veil_config_tls の証明書) */
    int http2;                           /* TLS: ALPN に h2 を出すか (既定 [server].http2_enabled) */
    int http3;                           /* TLS: 非 0 なら同じポートの UDP で HTTP/3 */
    const char *http3_listen;            /* HTTP/3 の UDP を別のアドレスにするとき */
    int allow_http;                      /* 平文: HTTP/1.1 を受けるか (既定 on) */
    int allow_h2c;                       /* 平文: h2c を受けるか (既定 on) */
    int secure_redirect;                 /* 平文: https へ 301 で返すか (既定 off) */
    const char *redirect_to;             /* 平文: リダイレクト先のポートを取る TLS のリスナー名 */
    uint32_t threads;                    /* このリスナーのワーカー数 */
    const char *unix_socket_permissions; /* unix:<path> のパーミッション ("0660" 等) */
} veil_listener_t;
/* 既定の値で初期化する: veil_listener_t l = VEIL_LISTENER_INIT; l.listen = "..."; */
#define VEIL_LISTENER_INIT { sizeof(veil_listener_t) }

/*
 * 待ち受けを 1 個足す ([[listener]])。ポートごとに 1 回呼ぶ。1 個でも足すと、ライブラリ既定の
 * 127.0.0.1:8080 (listen_cleartext) は veil_config_listen_cleartext で明示しない限り開かない。
 */
/* VEIL_ERR_INVALID_ARG: listener が NULL、listen が無い、size が 0 でも sizeof(veil_listener_t) 以上でもない。 */
int veil_config_add_listener(veil_config_t *cfg, const veil_listener_t *listener);

/* 設定を解放する。veil_run に渡した後は呼ばない。NULL は何もしない。 */
void veil_config_free(veil_config_t *cfg);

/* ---- ルート登録 ---- */

/*
 * ルートを登録する。method が NULL・空・"*" なら全メソッド。コールバックはハンドラ用プールで実行。
 * user_data はサーバ稼働中ずっと有効で、複数スレッドから同時に使っても安全であること。
 * パスは "/users/{id}" のように {name} でパラメータを取れる。
 */
int veil_register_route(veil_config_t *cfg, const char *path, const char *method,
                        veil_handler_fn fn, void *user_data);

/*
 * 拡張版。methods_csv はカンマ区切り ("GET,POST")。flags は VEIL_ROUTE_* の OR。
 * openapi_json は OpenAPI の Operation Object の JSON (NULL 可)。/openapi.json に反映される。
 */
int veil_register_route_ex(veil_config_t *cfg, const char *path, const char *methods_csv,
                           veil_handler_fn fn, void *user_data, uint32_t flags,
                           const char *openapi_json);

/* ---- 起動・停止 ---- */

/*
 * Starts the server and blocks until it stops (SIGINT / SIGTERM / veil_shutdown). cfg is consumed whether the
 * call succeeds or fails. Returns VEIL_OK after a server that started has stopped, or a negative error code.
 * A server that cannot start returns VEIL_ERR_RUNTIME: an invalid configuration or route (veil_last_error gives
 * the reason), or a failure while it starts, such as a port that is already in use or a certificate that
 * cannot be loaded (veil_last_error says that the server failed to start; the reason is on standard error or in
 * the error log).
 */
int veil_run(veil_config_t *cfg);

/* 実行中のサーバを graceful に停止する (別スレッドから呼べる)。 */
void veil_shutdown(void);

/* ---- リクエストのアクセサ ----
 *
 * 戻り値は NUL 終端ではない。長さは *len に入る (len は NULL 可)。
 * 見つからなければ NULL と長さ 0。ポインタはコールバックから戻るまで有効。
 */
const char *veil_request_method(const veil_request_t *req, size_t *len);
/* クエリを除いたパス (パーセントエンコードのまま)。 */
const char *veil_request_path(const veil_request_t *req, size_t *len);
/* "?" の後ろ。無ければ長さ 0。 */
const char *veil_request_query(const veil_request_t *req, size_t *len);
/* 本文 (バイナリ可)。 */
const char *veil_request_body(const veil_request_t *req, size_t *len);
/* ヘッダの値 (名前は大文字小文字を区別しない)。 */
const char *veil_request_header(const veil_request_t *req, const char *name, size_t *len);
/* パスパラメータ {name} の値 (パーセント復号済み)。 */
const char *veil_request_param(const veil_request_t *req, const char *name, size_t *len);
/* クエリパラメータの値 (最初の出現。+ と %XX を復号済み)。 */
const char *veil_request_query_param(const veil_request_t *req, const char *name, size_t *len);
/* 送信元 IP の文字列表現。 */
const char *veil_request_client_ip(const veil_request_t *req, size_t *len);

/* ---- multipart/form-data (F-266) ---- */

/* 1 パート。ポインタはコールバックの間だけ有効 (NUL 終端ではない)。 */
typedef struct {
    const char *name;          /* Content-Disposition の name (無ければ NULL) */
    size_t name_len;
    const char *filename;      /* filename (ファイルでなければ NULL。filename* は UTF-8 に復号済み) */
    size_t filename_len;
    const char *content_type;  /* パートの Content-Type (無ければ NULL) */
    size_t content_type_len;
    const char *data;          /* 中身 (一時ファイルに書いたときは NULL) */
    size_t data_len;
    intptr_t fd;               /* 一時ファイルの fd (Windows は HANDLE)。先頭に位置づけ済み。メモリなら -1。
                                  コールバックから戻ると veil が閉じる (残すなら dup する) */
    uint64_t size;             /* 中身のバイト数 */
} veil_part_t;

/*
 * 次のパートを *out に入れる。1 = 入れた、0 = 終わり。VEIL_ERR_FORM (400)・VEIL_ERR_TOO_LARGE (413)・
 * VEIL_ERR_STATE (multipart の本文ではない)。VEIL_ROUTE_FORM の無いルートは溜めた本文を解析する。
 */
int veil_multipart_next(const veil_request_t *req, veil_part_t *out);

/* ---- レスポンスのセッター (成功で 0、失敗で負のエラーコード) ---- */

/* ステータス (100-599)。 */
int veil_response_set_status(veil_response_t *resp, uint16_t status);
/* ヘッダを設定 (同名は置換)。CR/LF などの制御文字は拒否。 */
int veil_response_set_header(veil_response_t *resp, const char *name, const char *value);
/* 本文を設定 (コピーされる)。Content-Type は変えない。 */
int veil_response_set_body(veil_response_t *resp, const uint8_t *data, size_t len);
/* text/plain; charset=utf-8 の本文 (NUL 終端の UTF-8)。 */
int veil_response_set_text(veil_response_t *resp, const char *text);
/* application/json の本文 (呼び出し側が正しい JSON を渡す)。 */
int veil_response_set_json(veil_response_t *resp, const char *json);
/* この応答を圧縮しない (ルートが [route.compression] / [api] compression で圧縮するときも。F-270)。 */
int veil_response_no_compression(veil_response_t *resp);

/* ---- ストリーミング (F-210。ハンドラ用プールのルートだけ) ----
 *
 * veil_response_stream は resp に設定済みのステータスとヘッダを先に送り、本文を書くハンドルを返す。
 * ハンドルはコールバックから戻った後も別スレッドで使える。veil_stream_close で本文を終えて解放する
 * (閉じないと応答が終わらない)。INLINE のルート・2 回目は NULL。
 */
typedef struct veil_stream veil_stream_t;
veil_stream_t *veil_response_stream(veil_response_t *resp);
/* 本文の断片を送る (コピーする。満杯なら待つ)。切断されていたら VEIL_ERR_CLOSED。 */
int veil_stream_write(veil_stream_t *s, const uint8_t *data, size_t len);
/* 本文の後に送るトレーラを足す。 */
int veil_stream_set_trailer(veil_stream_t *s, const char *name, const char *value);
/* 本文を終えて (トレーラを送って) 解放する。NULL は何もしない。 */
void veil_stream_close(veil_stream_t *s);
/*
 * 要求本文の次の断片を buf へ読む。読んだバイト数、0 は終わり、負はエラー。届くまで待つ。
 * VEIL_ROUTE_STREAM_BODY のルートでは届いた順に、それ以外は全量の本文を順に返す。コールバックの中でだけ。
 */
int64_t veil_request_body_read(const veil_request_t *req, uint8_t *buf, size_t cap);

/* ---- gRPC (F-210) ----
 *
 * メッセージは符号化済みのバイト列 (protobuf-c・nanopb・upb 等で符号化・復号する)。コールバックは
 * ハンドラ用プールで呼ばれ、0 を返すと veil_grpc_set_status の状態 (未設定なら OK) で終える。非 0 は INTERNAL。
 * 何も送らずにエラーで終えると Trailers-Only の応答になる。
 */
#define VEIL_GRPC_UNARY            0u /* 1 要求 → 1 応答 */
#define VEIL_GRPC_SERVER_STREAMING 1u /* 1 要求 → 応答の列 */
#define VEIL_GRPC_CLIENT_STREAMING 2u /* 要求の列 → 1 応答 */
#define VEIL_GRPC_BIDI             3u /* 双方向 (全二重) */
typedef struct veil_grpc_call veil_grpc_call_t;
typedef int (*veil_grpc_fn)(veil_grpc_call_t *call, void *user_data);
/* path は "/<package>.<Service>/<Method>"。 */
int veil_register_grpc(veil_config_t *cfg, const char *path, uint32_t kind, veil_grpc_fn fn, void *user_data);
/* grpc.health.v1.Health (Check・Watch) を登録する。 */
int veil_register_grpc_health(veil_config_t *cfg);
/* gRPC のメソッドの型を OpenAPI に載せる FileDescriptorSet (protoc --include_imports --descriptor_set_out の出力)。
 * data はこの呼び出しの間だけ読む。 */
int veil_grpc_descriptors(veil_config_t *cfg, const uint8_t *data, size_t len);
/*
 * 次の受信メッセージ。1 = 受け取った (*data・*len は次の recv かコールバックの終わりまで有効)、0 = 終わり、
 * 負 = エラー (壊れた・大きすぎるメッセージ)。単項・サーバストリーミングは 1 通だけ返す。
 */
int veil_grpc_recv(veil_grpc_call_t *call, const uint8_t **data, size_t *len);
/* 送る (コピーする)。単項・クライアントストリーミングは 1 回だけ。切断されていたら VEIL_ERR_CLOSED。 */
int veil_grpc_send(veil_grpc_call_t *call, const uint8_t *data, size_t len);
/* 終えるときの状態 (0..16、message は NULL 可)。 */
int veil_grpc_set_status(veil_grpc_call_t *call, int code, const char *message);
/* 応答ヘッダ (最初の send より前だけ) と正常終了のトレーラ。 */
int veil_grpc_set_header(veil_grpc_call_t *call, const char *name, const char *value);
int veil_grpc_set_trailer(veil_grpc_call_t *call, const char *name, const char *value);
/* 要求メタデータの値 (大文字小文字を区別しない。NUL 終端ではない)。 */
const char *veil_grpc_metadata(const veil_grpc_call_t *call, const char *name, size_t *len);
/* 呼ばれたメソッド。 */
const char *veil_grpc_method(const veil_grpc_call_t *call, size_t *len);
/* 期限までの残りミリ秒 (期限なし -1、過ぎていれば 0)。 */
int64_t veil_grpc_deadline_ms(const veil_grpc_call_t *call);

/* ---- L4 (TCP/UDP、F-210) ----
 *
 * コールバックはハンドラ用プールで、接続ごとに 1 つずつ順に呼ばれる (同じ接続のコールバックは並行しない)。
 * veil_l4_write はコールバックの中でだけ呼べ、書いたデータはコールバックから戻った後に送られる。
 */
typedef struct veil_l4_conn veil_l4_conn_t;
typedef struct {
    int (*on_connect)(veil_l4_conn_t *conn, void *user_data);                              /* 非 0 で閉じる */
    int (*on_data)(veil_l4_conn_t *conn, const uint8_t *data, size_t len, void *user_data); /* 非 0 で閉じる */
    void (*on_close)(veil_l4_conn_t *conn, void *user_data);
} veil_l4_tcp_callbacks_t;
int veil_register_l4_tcp(veil_config_t *cfg, const char *name, const char *listen,
                         const veil_l4_tcp_callbacks_t *callbacks, void *user_data);
/*
 * HTTP/1.1 のプロトコルアップグレード (F-261): 応答を 101 Switching Protocols (Upgrade: protocol) にし、
 * 101 を書いた後の接続を上の L4 の TCP コールバックで受ける (on_connect → on_data … → on_close。
 * veil_l4_write・veil_l4_close が使える)。resp に設定済みのヘッダは 101 と一緒に送る。
 * 要求が Connection: upgrade + Upgrade を持たない・本文付き・HTTP/2・HTTP/3 なら 400 になる。h2c は予約 (500)。
 */
int veil_response_upgrade(veil_response_t *resp, const char *protocol, const veil_l4_tcp_callbacks_t *callbacks,
                          void *user_data);
int veil_l4_write(veil_l4_conn_t *conn, const uint8_t *data, size_t len);
void veil_l4_close(veil_l4_conn_t *conn);
const char *veil_l4_peer(const veil_l4_conn_t *conn, size_t *len);
void veil_l4_set_conn_data(veil_l4_conn_t *conn, void *data);
void *veil_l4_conn_data(const veil_l4_conn_t *conn);
typedef struct veil_l4_reply veil_l4_reply_t;
/* UDP: データグラムごとに呼ばれる。veil_l4_reply で返信する。 */
typedef int (*veil_l4_udp_fn)(const uint8_t *data, size_t len, const char *peer, veil_l4_reply_t *reply,
                              void *user_data);
int veil_register_l4_udp(veil_config_t *cfg, const char *name, const char *listen, veil_l4_udp_fn fn,
                         void *user_data);
int veil_l4_reply(veil_l4_reply_t *reply, const uint8_t *data, size_t len);

/* ---- WebSocket (RFC 6455、F-262) ----
 *
 * ハンドラの中で veil_ws_accept を呼ぶと応答が 101 になり、その後の接続をコールバックで受ける
 * (ハンドラ用プールで、接続ごとに 1 つずつ順に呼ばれる)。Ping への Pong・閉じる手順・断片の組み立て・
 * UTF-8 の検査は veil が行う。veil_ws_send・veil_ws_close は on_open から on_close が戻るまでの間なら
 * どのスレッドからでも呼べる (送信キューに積んで戻る)。HTTP/1.1 だけ (HTTP/2・HTTP/3 では 400)。
 */
#define VEIL_WS_TEXT   1
#define VEIL_WS_BINARY 2
typedef struct veil_ws veil_ws_t;
typedef struct {
    int (*on_open)(veil_ws_t *ws, void *user_data);                                          /* 非 0 で閉じる (on_close は呼ばれない) */
    int (*on_message)(veil_ws_t *ws, int opcode, const uint8_t *data, size_t len, void *user_data); /* 非 0 で閉じる (1000) */
    void (*on_close)(veil_ws_t *ws, uint16_t code, void *user_data); /* 相手の Close のコード (無ければ 1005、切断は 1006、停止は 1001)。on_open が 0 なら必ず 1 回呼ばれる */
} veil_ws_callbacks_t;
/* 0 = 受け入れた (resp は 101)。VEIL_ERR_STATE = ハンドシェイクが正しくない (resp は 400 か 426。そのまま返してよい)。 */
int veil_ws_accept(const veil_request_t *req, veil_response_t *resp, const veil_ws_callbacks_t *callbacks,
                   void *user_data);
/* 送る (コピーする)。VEIL_ERR_CLOSED = 閉じた後、VEIL_ERR_STATE = 送信キューが一杯 (16 MiB)、VEIL_ERR_UTF8 = テキストが UTF-8 でない。 */
int veil_ws_send(veil_ws_t *ws, int opcode, const uint8_t *data, size_t len);
/* code の Close を送って閉じる手順を始める。 */
int veil_ws_close(veil_ws_t *ws, uint16_t code);
const char *veil_ws_peer(const veil_ws_t *ws, size_t *len);
void veil_ws_set_data(veil_ws_t *ws, void *data);
void *veil_ws_data(const veil_ws_t *ws);

/* Options of veil_ws_accept_ex. Zero-filled means defaults; size is sizeof(veil_ws_options_t) or 0. */
typedef struct {
    size_t size;
    const char *protocols;   /* subprotocols the server speaks, comma-separated, preferred first (NULL = none) */
    const char *origins;     /* allowed Origin values, comma-separated; others get 403 (NULL = not checked) */
    size_t max_message_size; /* largest assembled message in bytes (0 = [api] websocket_max_message_size) */
    int auto_pong;           /* VEIL_DEFAULT (on) / VEIL_ON / VEIL_OFF */
} veil_ws_options_t;
#define VEIL_WS_OPTIONS_INIT { sizeof(veil_ws_options_t) }
/* veil_ws_accept with subprotocol selection, an Origin check and a message limit. VEIL_ERR_STATE with resp set
 * to 403 when the origin is not allowed (return resp as it is). `opts` may be NULL. */
int veil_ws_accept_ex(const veil_request_t *req, veil_response_t *resp, const veil_ws_callbacks_t *callbacks,
                      void *user_data, const veil_ws_options_t *opts);
/* The selected subprotocol (not NUL-terminated), or NULL when none. */
const char *veil_ws_protocol(const veil_ws_t *ws, size_t *len);

/* ---- Headers, protocol, per-request values, middleware, lifecycle ---- */

/* Adds a header (does not replace one of the same name; use it for several Set-Cookie). Control characters
 * such as CR and LF are rejected (VEIL_ERR_INVALID_ARG). */
int veil_response_add_header(veil_response_t *resp, const char *name, const char *value);

/* The number of request headers (each header counts once, also repeated names). */
size_t veil_request_header_count(const veil_request_t *req);
/* The name and value of the request header at `index` (in order of arrival; not NUL-terminated, valid until the
 * callback returns). The output pointers may be NULL. VEIL_ERR_INVALID_ARG when `index` is out of range. */
int veil_request_header_at(const veil_request_t *req, size_t index, const char **name, size_t *name_len,
                           const char **value, size_t *value_len);
/* The values of every header named `name` (case-insensitive), one per call: set *iter = 0, then call until it
 * returns NULL. Reads repeated headers such as the separate Cookie headers of HTTP/2. */
const char *veil_request_header_next(const veil_request_t *req, const char *name, size_t *iter, size_t *len);

#define VEIL_HTTP_1_1 11 /* HTTP/1.1 (and HTTP/1.0) */
#define VEIL_HTTP_2   20
#define VEIL_HTTP_3   30
/* 1 when the request arrived over TLS on veil's listener (HTTP/3 always). X-Forwarded-Proto is not consulted. */
int veil_request_is_tls(const veil_request_t *req);
/* VEIL_HTTP_1_1, VEIL_HTTP_2 or VEIL_HTTP_3 (0 for NULL). */
int veil_request_version(const veil_request_t *req);

/* Frees a value given to veil (veil_request_set_local, veil_response_after_send, lifecycle functions). */
typedef void (*veil_free_fn)(void *p);
/*
 * Attaches a value to the request under `key` (from a middleware to the handler, for example). A previous
 * value of the same key is released with its `free` function. `free` (may be NULL) is called once when the
 * request ends, from any thread.
 */
int veil_request_set_local(const veil_request_t *req, const char *key, void *val, veil_free_fn free);
/* The value set with veil_request_set_local, or NULL. */
void *veil_request_get_local(const veil_request_t *req, const char *key);

/*
 * Middleware for the C routes under a prefix. `before` runs before the handler: VEIL_MW_CONTINUE (0) goes on,
 * VEIL_MW_STOP (1) answers with `resp` as it is, a negative value answers 500. `after` runs after the handler
 * (and may change `resp`) for every middleware whose `before` continued; it is not called once the response
 * streams. Both run on the handler's thread (the handler pool; a worker for VEIL_ROUTE_INLINE routes) in the
 * same pool job as the handler. The middleware registered last is the outermost (its `before` runs first and
 * its `after` last), as with Rust's App::wrap_on. It does not apply to gRPC, static files or Rust plugins.
 */
#define VEIL_MW_CONTINUE 0
#define VEIL_MW_STOP     1
typedef int (*veil_before_fn)(const veil_request_t *req, veil_response_t *resp, void *user_data);
typedef void (*veil_after_fn)(const veil_request_t *req, veil_response_t *resp, void *user_data);
/* `prefix` NULL is "/". Either function may be NULL. user_data follows the rules of veil_register_route. */
int veil_register_middleware(veil_config_t *cfg, const char *prefix, veil_before_fn before, veil_after_fn after,
                             void *user_data);

/*
 * Calls func(user_data) once on the handler pool after the response has been sent (also when the client went
 * away), for work that should not delay the response (Rust's BackgroundTasks). For a streaming response it runs
 * after the body ends. Several calls run in order.
 */
int veil_response_after_send(veil_response_t *resp, veil_free_fn func, void *user_data);

/* Lifecycle. Startup functions run in order on the thread of veil_run before the listeners open; a non-zero
 * result stops startup (veil_run returns VEIL_ERR_RUNTIME). Shutdown functions run in reverse order on the same
 * thread after the server stopped, only when every startup function succeeded (also when the server then failed
 * to start, so that what the startup functions set up is released). veil_run first waits for the jobs the server
 * gave the handler pool (handlers, middleware, after-send functions) to finish; if some are still running after
 * [server] graceful_shutdown_timeout_secs (at least one second), the shutdown functions are not called, so that
 * the state they free stays valid. */
int veil_config_on_startup(veil_config_t *cfg, int (*func)(void *user_data), void *user_data);
int veil_config_on_shutdown(veil_config_t *cfg, veil_free_fn func, void *user_data);
/* Information about a worker thread (valid during the call). */
typedef struct {
    size_t size;          /* sizeof(veil_worker_info_t) */
    const char *listener; /* the listener's name (not NUL-terminated) */
    size_t listener_len;
    size_t index;         /* the worker's number within its listener */
} veil_worker_info_t;
/* Called on each worker thread when it starts (each listener has its own workers). It runs on the worker:
 * return quickly and never block. */
int veil_config_on_worker_start(veil_config_t *cfg, void (*func)(const veil_worker_info_t *info, void *user_data),
                                void *user_data);

/* ---- CORS and static directories ---- */

/* Zero-filled means defaults; size is sizeof(veil_cors_t) or 0. Arrays are read during the call only. */
typedef struct {
    size_t size;
    const char *prefix;                 /* only routes under this prefix (NULL = "/") */
    const char *const *origins;         /* allowed origins (a "*.example.com" host matches subdomains) */
    size_t n_origins;
    int any_origin;                     /* non-zero: every origin (not with credentials) */
    const char *const *methods;         /* none = GET, HEAD, POST, PUT, PATCH, DELETE */
    size_t n_methods;
    const char *const *headers;         /* allowed request headers */
    size_t n_headers;
    int any_header;                     /* non-zero: every requested header */
    const char *const *expose_headers;
    size_t n_expose_headers;
    int credentials;                    /* non-zero: Access-Control-Allow-Credentials: true */
    uint64_t max_age_secs;              /* preflight cache time (0 = default) */
} veil_cors_t;
#define VEIL_CORS_INIT { sizeof(veil_cors_t) }
/* Answers CORS preflights and adds the CORS headers (the Rust kit's Cors). The settings are checked here:
 * VEIL_ERR_CONFIG for mistakes such as any_origin with credentials. */
int veil_config_cors(veil_config_t *cfg, const veil_cors_t *cors);

/* Zero-filled means defaults; size is sizeof(veil_serve_options_t) or 0. */
typedef struct {
    size_t size;
    const char *index;      /* file for directory requests (NULL = index.html) */
    int cache;              /* VEIL_DEFAULT (on) / VEIL_ON / VEIL_OFF: open_file_cache and static_file_cache */
    int compression;        /* VEIL_DEFAULT (off) / VEIL_ON / VEIL_OFF: compress on the fly for HTTP/2 and HTTP/3 */
    const char *extra_toml; /* more [[route]] keys as TOML (NULL = none) */
} veil_serve_options_t;
#define VEIL_SERVE_OPTIONS_INIT { sizeof(veil_serve_options_t) }
/* Serves the directory `dir` under `prefix` with veil's file server (sendfile, kTLS, Range, ETag); requests do
 * not reach a handler or C middleware. `opts` may be NULL. */
int veil_config_serve_dir(veil_config_t *cfg, const char *prefix, const char *dir, const veil_serve_options_t *opts);

/* ---- gRPC reflection ---- */

/* Registers server reflection (grpc.reflection.v1 and v1alpha) for the services of a FileDescriptorSet
 * (protoc --include_imports --descriptor_set_out); their types also go to OpenAPI. VEIL_ERR_INVALID_ARG when it
 * is malformed. `data` is read during the call only. */
int veil_grpc_reflection(veil_config_t *cfg, const uint8_t *data, size_t len);

/* ---- Routes with options: JSON body validation ---- */

typedef struct veil_route_options {
    size_t size;
    uint32_t flags;                /* VEIL_ROUTE_* */
    const char *openapi_json;      /* an OpenAPI Operation Object (NULL = none) */
    const char *body_schema_json;  /* a JSON Schema of the body (NULL = no validation) */
} veil_route_options_t;
#define VEIL_ROUTE_OPTIONS_INIT { sizeof(veil_route_options_t) }
/* Like veil_register_route_ex, with options (`opts` may be NULL). With body_schema_json, a request whose
 * Content-Type is not application/json (or an application type with a "+json" suffix) is answered with 415, and a body that is not JSON
 * or does not match with 422 {"detail": [{"type", "loc", "msg"}]}, before the handler runs (loc starts
 * with "body"), and the schema becomes the operation's requestBody in OpenAPI. Supported keywords: type (also
 * "null" and lists of types), properties, required, additionalProperties, items, minItems, maxItems, minLength,
 * maxLength, pattern, enum, const, minimum, maximum, exclusiveMinimum, exclusiveMaximum, multipleOf,
 * format (email, uri), nullable, allOf, anyOf, oneOf, not; annotations (title, description, default, examples, ...)
 * are ignored. $ref and other keywords are rejected with VEIL_ERR_INVALID_ARG. Not with VEIL_ROUTE_STREAM_BODY or
 * VEIL_ROUTE_FORM. */
int veil_register_route_ex2(veil_config_t *cfg, const char *path, const char *methods_csv,
                            veil_handler_fn handler, void *user_data, const veil_route_options_t *opts);

/* ---- Deferred responses ---- */

typedef struct veil_deferred veil_deferred_t;
/* Turns the current request into a deferred one: the handler returns right away (its `resp` is no longer used)
 * and the response goes out when veil_deferred_complete is called, from any thread (for example from the callback
 * of veil_client_send_async). NULL on a VEIL_ROUTE_INLINE route or once the response was started. Middleware
 * "after" steps do not run on a deferred response. */
veil_deferred_t *veil_response_defer(veil_response_t *resp);
/* The response to build with veil_response_set_* (no streaming); valid until complete or free. */
veil_response_t *veil_deferred_response(veil_deferred_t *d);
/* Sends the response and frees `d`. VEIL_ERR_CLOSED when the client has gone. */
int veil_deferred_complete(veil_deferred_t *d);
/* 1 when the client has disconnected, 0 otherwise. */
int veil_deferred_is_closed(const veil_deferred_t *d);
/* Frees `d` without completing it: the client gets 500. */
void veil_deferred_free(veil_deferred_t *d);

/* ---- HTTP client ----
 * Calls run on a veil thread. The blocking forms (veil_client_send, veil_grpc_channel_unary,
 * veil_grpc_client_recv, veil_grpc_client_finish) are for handlers on the handler pool, setup functions and your
 * own threads; on a worker (VEIL_ROUTE_INLINE routes, worker-start functions) they return VEIL_ERR_STATE: use the
 * _async forms there. */

typedef struct veil_client veil_client_t;
typedef struct veil_client_response veil_client_response_t;

typedef struct veil_client_options {
    size_t size;
    uint64_t timeout_ms;          /* request timeout (0 = 30 s) */
    uint64_t connect_timeout_ms;  /* connect timeout (0 = 10 s) */
    int http2;                    /* VEIL_DEFAULT (ALPN over TLS, HTTP/1.1 in plain text) / VEIL_ON / VEIL_OFF */
    const char *ca_file;          /* trusted CA certificates, PEM (NULL = the system's) */
    const char *cert_file;        /* client certificate, PEM (with key_file) */
    const char *key_file;
    int insecure;                 /* non-zero: accept any server certificate (tests only) */
    const char *user_agent;       /* NULL = veil's */
    size_t max_response_size;     /* 0 = the default */
    int unix_sockets;             /* non-zero: accept http://unix:/path:/uri URLs */
} veil_client_options_t;
#define VEIL_CLIENT_OPTIONS_INIT { sizeof(veil_client_options_t) }

typedef struct veil_client_request {
    size_t size;
    const char *method;           /* NULL = GET */
    const char *url;              /* http:// or https:// */
    const char *const *headers;   /* name, value, name, value, ... */
    size_t n_headers;             /* number of pairs */
    const uint8_t *body;
    size_t body_len;
    uint64_t timeout_ms;          /* 0 = the client's */
} veil_client_request_t;
#define VEIL_CLIENT_REQUEST_INIT { sizeof(veil_client_request_t) }

/* A client with a connection pool; thread-safe, share one. `opts` may be NULL. NULL on error. */
veil_client_t *veil_client_new(const veil_client_options_t *opts);
void veil_client_free(veil_client_t *c);
/* Sends and waits; *out gets the response (any status code is a success). VEIL_ERR_TIMEOUT, VEIL_ERR_CLIENT,
 * VEIL_ERR_STATE (on a worker). */
int veil_client_send(const veil_client_t *c, const veil_client_request_t *req, veil_client_response_t **out);
/* Called on the handler pool: rc = VEIL_OK with `resp` (yours to free), or an error code with resp NULL and the
 * reason in veil_last_error(). */
typedef void (*veil_client_done_fn)(int rc, veil_client_response_t *resp, void *user_data);
/* Sends without waiting (works on workers too); the request is copied before return. */
int veil_client_send_async(const veil_client_t *c, const veil_client_request_t *req,
                           veil_client_done_fn done, void *user_data);
int veil_client_response_status(const veil_client_response_t *r);
/* Header values and the body are not NUL-terminated; valid until veil_client_response_free. */
const char *veil_client_response_header(const veil_client_response_t *r, const char *name, size_t *len);
size_t veil_client_response_header_count(const veil_client_response_t *r);
int veil_client_response_header_at(const veil_client_response_t *r, size_t i, const char **name, size_t *name_len,
                                   const char **value, size_t *value_len);
const uint8_t *veil_client_response_body(const veil_client_response_t *r, size_t *len);
void veil_client_response_free(veil_client_response_t *r);

/* ---- gRPC client ----
 * Messages are serialized bytes (encode them with your protobuf library). */

typedef struct veil_grpc_channel veil_grpc_channel_t;
typedef struct veil_grpc_client_call veil_grpc_client_call_t;

typedef struct veil_grpc_channel_options {
    size_t size;
    const char *ca_file;          /* trusted CA certificates, PEM (NULL = the system's) */
    const char *cert_file;        /* client certificate, PEM (with key_file) */
    const char *key_file;
    int gzip;                     /* non-zero: compress request messages */
    size_t max_message_size;      /* 0 = the default */
    uint64_t timeout_ms;          /* default deadline of calls (0 = none) */
} veil_grpc_channel_options_t;
#define VEIL_GRPC_CHANNEL_OPTIONS_INIT { sizeof(veil_grpc_channel_options_t) }

typedef struct veil_grpc_call_options {
    size_t size;
    uint64_t timeout_ms;          /* deadline (0 = the channel's) */
    const char *const *metadata;  /* name, value, ... (-bin names carry base64 text) */
    size_t n_metadata;            /* number of pairs */
} veil_grpc_call_options_t;
#define VEIL_GRPC_CALL_OPTIONS_INIT { sizeof(veil_grpc_call_options_t) }

/* A channel to `url` (http:// = h2c, https:// = TLS with ALPN h2). `opts` may be NULL. NULL on error. */
veil_grpc_channel_t *veil_grpc_channel_new(const char *url, const veil_grpc_channel_options_t *opts);
void veil_grpc_channel_free(veil_grpc_channel_t *ch);
/* Starts a call of any kind (`path` = /package.Service/Method): send with veil_grpc_client_send, end with
 * veil_grpc_client_close_send, read with veil_grpc_client_recv and veil_grpc_client_finish. NULL on error. */
veil_grpc_client_call_t *veil_grpc_channel_call(const veil_grpc_channel_t *ch, const char *path,
                                                const veil_grpc_call_options_t *opts);
/* One request message, waits for the end; *out is the finished call (recv and finish no longer wait). VEIL_OK
 * whatever the gRPC status; VEIL_ERR_STATE on a worker. */
int veil_grpc_channel_unary(const veil_grpc_channel_t *ch, const char *path, const uint8_t *msg, size_t len,
                            const veil_grpc_call_options_t *opts, veil_grpc_client_call_t **out);
/* Called on the handler pool with the finished call (yours to free). */
typedef void (*veil_grpc_done_fn)(veil_grpc_client_call_t *call, void *user_data);
int veil_grpc_channel_unary_async(const veil_grpc_channel_t *ch, const char *path, const uint8_t *msg, size_t len,
                                  const veil_grpc_call_options_t *opts, veil_grpc_done_fn done, void *user_data);
/* Sends one message (copied). VEIL_ERR_CLOSED once the call ended or sending was closed. */
int veil_grpc_client_send(veil_grpc_client_call_t *c, const uint8_t *msg, size_t len);
int veil_grpc_client_close_send(veil_grpc_client_call_t *c);
/* 1 = the next message is in *data and *len (valid until the next recv or the free), 0 = no more messages,
 * negative = error (VEIL_ERR_STATE on a worker while the call runs). */
int veil_grpc_client_recv(veil_grpc_client_call_t *c, const uint8_t **data, size_t *len);
/* Waits for the end; returns the gRPC status code (0 = OK) or a negative error. */
int veil_grpc_client_finish(veil_grpc_client_call_t *c);
/* After finish: the status message (not NUL-terminated). */
const char *veil_grpc_client_status_message(const veil_grpc_client_call_t *c, size_t *len);
/* Response metadata (headers, then trailers after finish); not NUL-terminated, or NULL. The value stays valid until
 * the call is freed (it does not invalidate a message from veil_grpc_client_recv). */
const char *veil_grpc_client_metadata(veil_grpc_client_call_t *c, const char *name, size_t *len);
/* The status becomes CANCELLED (1) unless the call already ended. */
void veil_grpc_client_cancel(veil_grpc_client_call_t *c);
/* Frees a call, cancelling it when it still runs. */
void veil_grpc_client_call_free(veil_grpc_client_call_t *c);

/* ---- In-process tests ---- */

typedef struct veil_test veil_test_t;
typedef struct veil_test_response veil_test_response_t;

typedef struct veil_test_request {
    size_t size;
    const char *method;           /* NULL = GET */
    const char *target;           /* path and query: "/users/1?x=2" */
    const char *const *headers;   /* name, value, ... */
    size_t n_headers;             /* number of pairs */
    const uint8_t *body;
    size_t body_len;
    int version;                  /* 0 or VEIL_HTTP_1_1 / VEIL_HTTP_2 / VEIL_HTTP_3 */
    int tls;                      /* non-zero: as if received over TLS */
    const char *client_ip;        /* NULL = 127.0.0.1 */
} veil_test_request_t;
#define VEIL_TEST_REQUEST_INIT { sizeof(veil_test_request_t) }

/* Builds the app of `cfg` without opening sockets (setup functions run now; `cfg` is consumed). NULL on error. */
veil_test_t *veil_test_new(veil_config_t *cfg);
/* Frees the app and runs the shutdown functions. */
void veil_test_free(veil_test_t *t);
/* Calls a route on this thread (with middleware, plugins, validation and the handler pool) and waits for the
 * whole response. Not from a handler or a worker. */
int veil_test_request(const veil_test_t *t, const veil_test_request_t *req, veil_test_response_t **out);
int veil_test_response_status(const veil_test_response_t *r);
const char *veil_test_response_header(const veil_test_response_t *r, const char *name, size_t *len);
size_t veil_test_response_header_count(const veil_test_response_t *r);
int veil_test_response_header_at(const veil_test_response_t *r, size_t i, const char **name, size_t *name_len,
                                 const char **value, size_t *value_len);
const uint8_t *veil_test_response_body(const veil_test_response_t *r, size_t *len);
/* Trailers of a streamed body. */
const char *veil_test_response_trailer(const veil_test_response_t *r, const char *name, size_t *len);
void veil_test_response_free(veil_test_response_t *r);

/* ---- その他 ---- */

/* 呼び出しスレッドで最後に起きたエラーのメッセージ (NUL 終端)。無ければ NULL。 */
const char *veil_last_error(void);
/* ライブラリのバージョン (NUL 終端、静的)。 */
const char *veil_version(void);

#ifdef __cplusplus
}
#endif

#endif /* VEIL_H */
