package main

// Клиенты внутренних gRPC-сервисов (Rust): audit, search, data (export + stats).
//
// Каждый вызов несёт заголовок authorization: Bearer <GRPC_SERVICE_TOKEN>.
// Права доступа проверяет backend до вызова; сервисы доверяют только вызовам с токеном.
//
// Если сервис недоступен, REST-обработчики отвечают 503. Исключение — аудит:
// событие не теряется, оно пишется напрямую в БД (logExtendedAudit).

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log"
	"os"
	"sync"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"

	auditpb "github.com/kirin2461/Nemaxks/backend/proto/audit"
	exportpb "github.com/kirin2461/Nemaxks/backend/proto/export"
	searchpb "github.com/kirin2461/Nemaxks/backend/proto/search"
	statspb "github.com/kirin2461/Nemaxks/backend/proto/stats"
)

// errServiceUnavailable означает, что gRPC-клиенты не инициализированы или сервис недоступен.
var errServiceUnavailable = errors.New("internal service unavailable")

type rustClients struct {
	audit  auditpb.AuditServiceClient
	search searchpb.SearchServiceClient
	data   *grpc.ClientConn // общий для export и stats
	export exportpb.ExportServiceClient
	stats  statspb.StatsServiceClient
	conns  []*grpc.ClientConn
}

var (
	grpcMu  sync.RWMutex
	clients *rustClients
)

// serviceToken добавляет service token в metadata каждого вызова.
type serviceToken struct{ token string }

func (t serviceToken) GetRequestMetadata(ctx context.Context, uri ...string) (map[string]string, error) {
	return map[string]string{"authorization": "Bearer " + t.token}, nil
}

// RequireTransportSecurity: TLS не используется, сервисы в закрытой сети compose.
func (serviceToken) RequireTransportSecurity() bool { return false }

func envOr(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

// InitGRPCClients создаёт клиенты к Rust-сервисам. Вызывать один раз при старте.
// Без GRPC_SERVICE_TOKEN (короче 32 символов) сервер не должен считать gRPC готовым.
func InitGRPCClients() error {
	token := os.Getenv("GRPC_SERVICE_TOKEN")
	if len(token) < 32 {
		return errors.New("GRPC_SERVICE_TOKEN must be set and at least 32 characters")
	}

	dial := func(addr string) (*grpc.ClientConn, error) {
		// NewClient не соединяется сразу: соединение поднимается при первом вызове.
		conn, err := grpc.NewClient(addr,
			grpc.WithTransportCredentials(insecure.NewCredentials()),
			grpc.WithPerRPCCredentials(serviceToken{token: token}),
		)
		if err != nil {
			return nil, fmt.Errorf("dial %s: %w", addr, err)
		}
		return conn, nil
	}

	auditConn, err := dial(envOr("AUDIT_GRPC_ADDR", "localhost:50051"))
	if err != nil {
		return err
	}
	searchConn, err := dial(envOr("SEARCH_GRPC_ADDR", "localhost:50052"))
	if err != nil {
		auditConn.Close()
		return err
	}
	dataConn, err := dial(envOr("DATA_GRPC_ADDR", "localhost:50053"))
	if err != nil {
		auditConn.Close()
		searchConn.Close()
		return err
	}

	c := &rustClients{
		audit:  auditpb.NewAuditServiceClient(auditConn),
		search: searchpb.NewSearchServiceClient(searchConn),
		data:   dataConn,
		export: exportpb.NewExportServiceClient(dataConn),
		stats:  statspb.NewStatsServiceClient(dataConn),
		conns:  []*grpc.ClientConn{auditConn, searchConn, dataConn},
	}

	grpcMu.Lock()
	clients = c
	grpcMu.Unlock()
	log.Println("[gRPC] Rust services configured (audit, search, data)")
	return nil
}

// CloseGRPCClients закрывает соединения (для graceful shutdown).
func CloseGRPCClients() {
	grpcMu.Lock()
	defer grpcMu.Unlock()
	if clients == nil {
		return
	}
	for _, conn := range clients.conns {
		conn.Close()
	}
	clients = nil
}

func rustOrError() (*rustClients, error) {
	grpcMu.RLock()
	defer grpcMu.RUnlock()
	if clients == nil {
		return nil, errServiceUnavailable
	}
	return clients, nil
}

// LogAuditViaGRPC отправляет событие в audit-service асинхронно.
// Если сервис недоступен или вернул ошибку, событие пишется напрямую в БД.
func LogAuditViaGRPC(userID uint, action, targetType, targetID, scope, details, ip, ua string) {
	go func() {
		c, err := rustOrError()
		if err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			_, err = c.audit.LogEvent(ctx, &auditpb.LogEventRequest{
				UserId:     uint64(userID),
				Action:     action,
				TargetType: targetType,
				TargetId:   targetID,
				Scope:      scope,
				Details:    details,
				IpAddress:  ip,
				UserAgent:  ua,
			})
		}
		if err != nil {
			log.Printf("[gRPC] audit LogEvent failed, writing directly to DB: %v", err)
			logExtendedAudit(userID, action, targetType, targetID, scope, details, ip, ua)
		}
	}()
}

// SearchDirectMessagesViaGRPC ищет по личным сообщениям пользователя.
// peerID = 0 — по всем диалогам.
func SearchDirectMessagesViaGRPC(ctx context.Context, userID, peerID uint, query string, limit int) ([]DirectMessage, error) {
	c, err := rustOrError()
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()

	resp, err := c.search.SearchDirectMessages(ctx, &searchpb.SearchDirectMessagesRequest{
		UserId: uint64(userID),
		PeerId: uint64(peerID),
		Query:  query,
		Limit:  int32(limit),
	})
	if err != nil {
		return nil, err
	}

	out := make([]DirectMessage, 0, len(resp.Messages))
	for _, m := range resp.Messages {
		createdAt, _ := time.Parse(time.RFC3339, m.CreatedAt)
		out = append(out, DirectMessage{
			ID:         uint(m.Id),
			SenderID:   uint(m.SenderId),
			ReceiverID: uint(m.ReceiverId),
			Content:    m.Content,
			CreatedAt:  createdAt,
		})
	}
	return out, nil
}

// IndexChannelMessageViaGRPC добавляет сообщение канала в поисковый индекс асинхронно.
// Ошибка не влияет на ответ клиенту: сообщение уже сохранено в БД.
func IndexChannelMessageViaGRPC(msgID, channelID, guildID, authorID uint, content string, createdAt time.Time) {
	go func() {
		c, err := rustOrError()
		if err != nil {
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if _, err := c.search.IndexMessage(ctx, &searchpb.IndexMessageRequest{
			MessageId: uint64(msgID),
			Content:   content,
			AuthorId:  uint64(authorID),
			ChannelId: fmt.Sprint(channelID),
			GuildId:   fmt.Sprint(guildID),
			CreatedAt: createdAt.UTC().Format(time.RFC3339Nano),
		}); err != nil {
			log.Printf("[gRPC] IndexMessage failed for message %d: %v", msgID, err)
		}
	}()
}

// GetAuditLogsViaGRPC возвращает страницу журнала аудита и общее число записей.
func GetAuditLogsViaGRPC(ctx context.Context, page, limit int) ([]ExtendedAuditLog, int64, error) {
	c, err := rustOrError()
	if err != nil {
		return nil, 0, err
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()

	resp, err := c.audit.GetLogs(ctx, &auditpb.GetLogsRequest{
		Page:  int32(page),
		Limit: int32(limit),
	})
	if err != nil {
		return nil, 0, err
	}

	logs := make([]ExtendedAuditLog, 0, len(resp.Logs))
	for _, l := range resp.Logs {
		createdAt, _ := time.Parse(time.RFC3339, l.CreatedAt)
		logs = append(logs, ExtendedAuditLog{
			ID:         uint(l.Id),
			UserID:     uint(l.UserId),
			Action:     l.Action,
			TargetType: l.TargetType,
			TargetID:   l.TargetId,
			Scope:      l.Scope,
			Details:    l.Details,
			IPAddress:  l.IpAddress,
			CreatedAt:  createdAt,
		})
	}
	return logs, resp.Total, nil
}

// exportStream читает поток ExportChannel по одному чанку.
type exportStream struct {
	stream exportpb.ExportService_ExportChannelClient
	cancel context.CancelFunc
}

// openExportStream открывает поток экспорта. Права уже проверены в обработчике.
func openExportStream(parent context.Context, channelID uint, format string) (*exportStream, error) {
	c, err := rustOrError()
	if err != nil {
		return nil, err
	}
	// Экспорт большого канала может идти долго, поэтому таймаут шире, чем у обычных вызовов.
	ctx, cancel := context.WithTimeout(parent, 10*time.Minute)
	stream, err := c.export.ExportChannel(ctx, &exportpb.ExportChannelRequest{
		ChannelId: uint64(channelID),
		Format:    format,
	})
	if err != nil {
		cancel()
		return nil, err
	}
	return &exportStream{stream: stream, cancel: cancel}, nil
}

// next возвращает следующий чанк или io.EOF в конце потока.
func (e *exportStream) next() (*exportpb.ExportChunk, error) {
	return e.stream.Recv()
}

func (e *exportStream) Close() { e.cancel() }

// GetPlatformStatsViaGRPC возвращает агрегированные счётчики (параллельно считаются в data-service).
func GetPlatformStatsViaGRPC(ctx context.Context) (*statspb.PlatformStats, error) {
	c, err := rustOrError()
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	return c.stats.GetPlatformStats(ctx, &statspb.GetPlatformStatsRequest{})
}

// isStreamEnd отделяет штатное окончание потока от ошибки.
func isStreamEnd(err error) bool { return errors.Is(err, io.EOF) }
