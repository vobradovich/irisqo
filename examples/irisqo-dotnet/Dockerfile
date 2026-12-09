# The shop of this example. Build context: this directory.
FROM mcr.microsoft.com/dotnet/sdk:11.0 AS build
WORKDIR /src
COPY Directory.Packages.props Directory.Build.props .editorconfig ./
COPY Shop/Shop.csproj Shop/
RUN dotnet restore Shop/Shop.csproj
COPY Shop/ Shop/
RUN dotnet publish Shop/Shop.csproj -c Release -o /app --no-restore

FROM mcr.microsoft.com/dotnet/aspnet:11.0
WORKDIR /app
COPY --from=build /app .
ENV ASPNETCORE_URLS=http://+:8080
EXPOSE 8080
ENTRYPOINT ["dotnet", "Shop.dll"]
