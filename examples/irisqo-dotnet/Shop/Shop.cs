using System.Text.Json.Serialization;
using Microsoft.EntityFrameworkCore;

namespace Shop;

public sealed class Order
{
    public long Id { get; set; }
    public string Item { get; set; } = "";
    public string Status { get; set; } = "pending";
    public DateTimeOffset? RemindedAt { get; set; }
}

public sealed class Receipt
{
    public long OrderId { get; set; }
    public string Item { get; set; } = "";
}

public sealed class Report
{
    public long Id { get; set; }
    /// <summary>The job of the run that wrote it: a repeat of the run writes no second one.</summary>
    public long JobId { get; set; }
    /// <summary>The time of the run by its schedule; none on a run not of a schedule.</summary>
    public DateTimeOffset? For { get; set; }
    public DateTimeOffset At { get; set; }
    public int Orders { get; set; }
    public int Confirmed { get; set; }
}

/// <summary>An outcome of a job, as a webhook of irisqo reported it.</summary>
public sealed class JobEvent
{
    public string WebhookId { get; set; } = "";
    public long JobId { get; set; }
    public string Type { get; set; } = "";
}

public sealed class ShopDb(DbContextOptions<ShopDb> options) : DbContext(options)
{
    public DbSet<Order> Orders => Set<Order>();
    public DbSet<Receipt> Receipts => Set<Receipt>();
    public DbSet<Report> Reports => Set<Report>();
    public DbSet<JobEvent> JobEvents => Set<JobEvent>();

    protected override void OnModelCreating(ModelBuilder model)
    {
        model.Entity<Order>().ToTable("orders").HasKey(o => o.Id);
        model.Entity<Receipt>().ToTable("receipts").HasKey(r => r.OrderId);
        model.Entity<Report>().ToTable("reports").HasKey(r => r.Id);
        model.Entity<JobEvent>().ToTable("job_events").HasKey(e => e.WebhookId);
    }

    // the unique keys a repeat of a delivery breaks (SaveChangesOnceAsync)
    public const string ReceiptKey = "receipts_order";
    public const string ReportKey = "reports_job";
    public const string JobEventKey = "job_events_webhook";

    /// <summary>The tables (a real service has EF migrations). Not <c>EnsureCreated</c>: it does nothing in a database
    /// that already has tables, as one with the schema of irisqo.</summary>
    public const string Schema = """
        CREATE TABLE IF NOT EXISTS orders (
            "Id" bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            "Item" text NOT NULL,
            "Status" text NOT NULL,
            "RemindedAt" timestamptz NULL
        );
        CREATE TABLE IF NOT EXISTS receipts ("OrderId" bigint CONSTRAINT receipts_order PRIMARY KEY, "Item" text NOT NULL);
        CREATE TABLE IF NOT EXISTS reports (
            "Id" bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            "JobId" bigint NOT NULL CONSTRAINT reports_job UNIQUE,
            "For" timestamptz NULL,
            "At" timestamptz NOT NULL,
            "Orders" int NOT NULL,
            "Confirmed" int NOT NULL
        );
        CREATE TABLE IF NOT EXISTS job_events ("WebhookId" text CONSTRAINT job_events_webhook PRIMARY KEY, "JobId" bigint NOT NULL, "Type" text NOT NULL);
        """;
}

/// <summary>The address of this service as irisqo reaches it (<c>Shop:Url</c>): never localhost.</summary>
public sealed record ShopUrl(string Base)
{
    public string For(string path) => Base.TrimEnd('/') + path;
}

public sealed record NewOrder(string Item);
public sealed record OrderRef(long OrderId);
public sealed record OrderReminder(long OrderId, [property: JsonRequired] DateTimeOffset At);
public sealed record OrderConfirmed(long OrderId, string Item);

/// <summary>The body of a webhook of irisqo, the fields read here (docs/callbacks.md).</summary>
public sealed record IrisqoWebhook(string Type, IrisqoWebhookData Data);
public sealed record IrisqoWebhookData(IrisqoWebhookJob Job);
public sealed record IrisqoWebhookJob(long Id);
