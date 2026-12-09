using System.Data.Common;
using System.Net;
using System.Net.Sockets;
using DotNet.Testcontainers.Builders;
using DotNet.Testcontainers.Configurations;
using DotNet.Testcontainers.Containers;
using DotNet.Testcontainers.Networks;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Mvc.Testing;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Diagnostics;
using Microsoft.Extensions.Configuration;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;
using Npgsql;
using Testcontainers.PostgreSql;
using TUnit.Core.Interfaces;

namespace Shop.Tests;

/// <summary>
/// Real irisqo and Postgres in containers, the shop in this process on a real port: irisqo calls it
/// as <c>host.testcontainers.internal</c>. The image is <c>IRISQO_IMAGE</c>, else <c>irisqo:dev</c>
/// (<c>docker build -t irisqo:dev .</c> at the root of the repository): it must sign deliveries.
/// </summary>
public sealed class IrisqoStack : IAsyncInitializer, IAsyncDisposable
{
    public const string SigningKey = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    private INetwork _network = null!;
    private PostgreSqlContainer _postgres = null!;
    private IContainer _irisqo = null!;
    private ShopFactory _shop = null!;

    public ShopUrl CallbackUrl { get; private set; } = null!;
    public string IrisqoUrl { get; private set; } = "";
    public string ConnectionString { get; private set; } = "";
    public IServiceProvider Services => _shop.Services;
    public HttpClient ShopHttp { get; private set; } = null!;
    public HttpClient IrisqoHttp { get; private set; } = null!;
    public CommitFault BeforeCommit { get; } = new("before-commit", before: true);
    public CommitFault AfterCommit { get; } = new("after-commit", before: false);

    public async Task InitializeAsync()
    {
        var port = FreePort();
        _network = new NetworkBuilder().Build();
        _postgres = new PostgreSqlBuilder("postgres:18")
            .WithNetwork(_network).WithNetworkAliases("postgres")
            .WithDatabase("shop").WithUsername("postgres").WithPassword("shop")
            .Build();
        await Task.WhenAll(TestcontainersSettings.ExposeHostPortsAsync((ushort)port), StartPostgresAsync());
        ConnectionString = _postgres.GetConnectionString();

        // The first start creates the schema of irisqo in the database of the shop.
        _irisqo = new ContainerBuilder(Environment.GetEnvironmentVariable("IRISQO_IMAGE") ?? "irisqo:dev")
            .WithNetwork(_network)
            .WithEnvironment("IRISQO_DB_URL", "postgres://postgres:shop@postgres/shop")
            .WithEnvironment("IRISQO_SIGNING_KEY", SigningKey)
            .WithEnvironment("IRISQO_ALLOW_TARGETS", "10.0.0.0/8,172.16.0.0/12,192.168.0.0/16")
            .WithPortBinding(8102, true)
            .WithWaitStrategy(Wait.ForUnixContainer().UntilHttpRequestIsSucceeded(r => r.ForPort(8102).ForPath("/ready")))
            .Build();
        await _irisqo.StartAsync();
        IrisqoUrl = $"http://{_irisqo.Hostname}:{_irisqo.GetMappedPublicPort(8102)}";
        IrisqoHttp = new HttpClient { BaseAddress = new Uri(IrisqoUrl) };

        CallbackUrl = new ShopUrl($"http://host.testcontainers.internal:{port}");
        _shop = new ShopFactory(port, new Dictionary<string, string?>
        {
            ["ConnectionStrings:Shop"] = ConnectionString,
            ["Irisqo:BaseUrl"] = IrisqoUrl,
            ["Shop:Url"] = CallbackUrl.Base,
            ["Irisqo:SigningKeys:0"] = SigningKey,
        }, BeforeCommit, AfterCommit);
        _shop.StartServer();
        ShopHttp = new HttpClient { BaseAddress = new Uri($"http://localhost:{port}") };
    }

    private async Task StartPostgresAsync()
    {
        await _network.CreateAsync();
        await _postgres.StartAsync();
    }

    public async ValueTask DisposeAsync()
    {
        ShopHttp?.Dispose();
        IrisqoHttp?.Dispose();
        if (_shop is not null)
            await _shop.DisposeAsync();
        if (_irisqo is not null)
            await _irisqo.DisposeAsync();
        if (_postgres is not null)
            await _postgres.DisposeAsync();
        if (_network is not null)
            await _network.DeleteAsync();
    }

    public async Task<int> ScalarAsync(string sql, params object[] args)
    {
        await using var connection = new NpgsqlConnection(ConnectionString);
        await connection.OpenAsync();
        await using var command = new NpgsqlCommand(sql, connection);
        foreach (var arg in args)
            command.Parameters.AddWithValue(arg);
        return Convert.ToInt32(await command.ExecuteScalarAsync());
    }

    private static int FreePort()
    {
        using var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        return ((IPEndPoint)listener.LocalEndpoint).Port;
    }

    // Fail once for the designated order only. Other tests share this host and run concurrently.
    public sealed class CommitFault(string item, bool before) : DbTransactionInterceptor
    {
        public string Item => item;
        public long? OrderId { get; private set; }

        private void FailOnce(DbContext? db)
        {
            if (OrderId is null && db is ShopDb shop && shop.Orders.Local.FirstOrDefault(o => o.Item == item) is { } order)
            {
                OrderId = order.Id;
                throw new TimeoutException("Simulated connection loss at commit.");
            }
        }

        public override ValueTask<InterceptionResult> TransactionCommittingAsync(DbTransaction transaction,
            TransactionEventData eventData, InterceptionResult result, CancellationToken cancellationToken = default)
        {
            if (before)
                FailOnce(eventData.Context);
            return ValueTask.FromResult(result);
        }

        public override Task TransactionCommittedAsync(DbTransaction transaction, TransactionEndEventData eventData,
            CancellationToken cancellationToken = default)
        {
            if (!before)
                FailOnce(eventData.Context);
            return Task.CompletedTask;
        }
    }

    private sealed class ShopFactory : WebApplicationFactory<Program>
    {
        private readonly Dictionary<string, string?> _settings;
        private readonly IInterceptor[] _interceptors;

        public ShopFactory(int port, Dictionary<string, string?> settings, params IInterceptor[] interceptors)
        {
            _settings = settings;
            _interceptors = interceptors;
            UseKestrel(port);
        }

        // Program reads Shop:Url before builder.Build(), when ConfigureWebHost runs.
        protected override IHost CreateHost(IHostBuilder builder)
        {
            builder.ConfigureHostConfiguration(c => c.AddInMemoryCollection(_settings));
            return base.CreateHost(builder);
        }

        // Not Development: there a body that does not bind is thrown and logged as a failure, not answered 400 quietly.
        protected override void ConfigureWebHost(IWebHostBuilder builder) =>
            builder.UseEnvironment("Testing")
                .ConfigureServices(services => services.ConfigureDbContext<ShopDb>(o => o.AddInterceptors(_interceptors)));
    }
}
